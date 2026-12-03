//! Persistent controls, with a single mutation gate per physical device.
use super::service::{Client, Device, Snapshot};
use crate::core::runtime::RuntimeHandle;
use gtk::prelude::*;
use gtk::{Box as GtkBox, Button, DropDown, Label, Orientation};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(super) struct Context {
    pub client: Client,
    pub handle: tokio::runtime::Handle,
    pub runtime: RuntimeHandle,
    pub cancellation: CancellationToken,
    pub wake: async_channel::Sender<()>,
    pub available: Rc<Cell<bool>>,
    pub epoch: Rc<Cell<u64>>,
}
#[derive(Default)]
pub struct Gate {
    busy: Cell<bool>,
    generation: Cell<u64>,
    route: RefCell<String>,
}
impl Gate {
    pub fn update_route(&self, device: &Device, snapshot: &Snapshot) {
        let route = format!(
            "{}|{}|{}",
            device.serial,
            device.state,
            snapshot
                .session(device)
                .map(|s| s.session_id.as_str())
                .unwrap_or("")
        );
        if *self.route.borrow() != route {
            *self.route.borrow_mut() = route;
            self.generation.set(self.generation.get().wrapping_add(1));
        }
    }
    fn begin(&self, context: &Context) -> bool {
        context.available.get() && !context.cancellation.is_cancelled() && !self.busy.replace(true)
    }
    fn end(&self) {
        self.busy.set(false);
    }
}
#[derive(Clone, Copy)]
pub(super) enum Kind {
    CaptureProfile,
    PreviewProfile,
    PreviewMode,
}

pub(super) struct Choice {
    pub widget: DropDown,
    kind: Kind,
    values: Vec<&'static str>,
    updating: Cell<bool>,
    own_busy: Cell<bool>,
    confirmed: Cell<u32>,
    allowed: Cell<bool>,
    gate: Rc<Gate>,
}
impl Choice {
    pub fn new(
        target: &str,
        kind: Kind,
        status: &Label,
        context: &Context,
        gate: Rc<Gate>,
    ) -> Rc<Self> {
        let (labels, values) = match kind {
            Kind::CaptureProfile => (
                vec!["采集档位：节能", "采集档位：均衡", "采集档位：实时"],
                vec!["eco", "balanced", "realtime"],
            ),
            Kind::PreviewMode => (
                vec!["预览：关闭", "预览：五秒", "预览：实时"],
                vec!["off", "five_seconds", "realtime"],
            ),
            Kind::PreviewProfile => (
                vec![
                    "预览档位：自动",
                    "预览档位：节能",
                    "预览档位：均衡",
                    "预览档位：实时",
                ],
                vec!["auto", "eco", "balanced", "realtime"],
            ),
        };
        let widget = DropDown::from_strings(&labels);
        widget.update_property(&[gtk::accessible::Property::Label(labels[0])]);
        widget.set_sensitive(false);
        let choice = Rc::new(Self {
            widget,
            kind,
            values,
            updating: Cell::new(false),
            own_busy: Cell::new(false),
            confirmed: Cell::new(0),
            allowed: Cell::new(false),
            gate,
        });
        choice.widget.connect_selected_notify({
            let weak=Rc::downgrade(&choice);let target=target.to_owned();let context=context.clone();let status=status.downgrade();
            move |widget| {
                let Some(choice)=weak.upgrade() else {return;};
                if choice.updating.get()||widget.selected()==choice.confirmed.get(){return;}
                let selected=widget.selected();let Some(value)=choice.values.get(selected as usize).copied() else {return;};
                if !choice.allowed.get()||!choice.gate.begin(&context){choice.restore();return;}
                choice.own_busy.set(true);widget.set_sensitive(false);
                if let Some(status)=status.upgrade(){status.set_text("正在切换…");}
                let epoch=context.epoch.get();let route_epoch=choice.gate.generation.get();let lease=context.runtime.begin_interaction(Duration::from_secs(45));let client=context.client.clone();let token=context.cancellation.clone();let target=target.clone();
                let task=context.handle.spawn(async move {tokio::select!{_=token.cancelled()=>None,result=async {
                    // Only changing the capture preset rebuilds the session.
                    match kind {Kind::CaptureProfile=>client.set_capture_profile(&target,value).await,Kind::PreviewProfile=>client.set_preview_profile(&target,value).await,Kind::PreviewMode=>client.set_preview_mode(&target,value).await}
                }=>Some(result)}});
                let weak=Rc::downgrade(&choice);let status=status.clone();let context=context.clone();let gate=choice.gate.clone();
                glib::MainContext::default().spawn_local(async move {
                    let _lease=lease;let result=task.await;gate.end();
                    let Some(choice)=weak.upgrade() else {return;};choice.own_busy.set(false);
                    // A capture switch itself changes the session ID. The
                    // card and gate still belong to the same physical device.
                    if context.epoch.get()==epoch&&context.available.get()&&(matches!(kind,Kind::CaptureProfile)||gate.generation.get()==route_epoch){match result {
                        Ok(Some(Ok(())))=>{choice.confirmed.set(selected);if let Some(status)=status.upgrade(){status.set_text("已切换");}},
                        Ok(Some(Err(error)))=>{choice.restore();if let Some(status)=status.upgrade(){status.set_text(&format!("切换失败：{error}"));}},
                        _=>choice.restore(),
                    }}else{choice.restore();}
                    choice.widget.set_sensitive(choice.allowed.get()&&context.available.get());let _=context.wake.try_send(());
                });
            }
        });
        choice
    }
    fn restore(&self) {
        self.updating.set(true);
        self.widget.set_selected(self.confirmed.get());
        self.updating.set(false);
    }
    pub fn update(&self, value: Option<&str>, allowed: bool) {
        // Keep the capture selector usable when a preset cannot start. The
        // user can explicitly choose a lower preset without an active session.
        self.allowed
            .set(allowed && (matches!(self.kind, Kind::CaptureProfile) || value.is_some()));
        if !self.own_busy.get() {
            self.confirmed.set(
                value
                    .and_then(|v| self.values.iter().position(|x| *x == v))
                    .map(|i| i as u32)
                    .unwrap_or(gtk::INVALID_LIST_POSITION),
            );
            self.restore();
        }
        self.widget
            .set_sensitive(self.allowed.get() && !self.gate.busy.get());
    }
    pub fn unavailable(&self) {
        self.allowed.set(false);
        self.widget.set_sensitive(false);
    }
}

pub(super) struct Scripts {
    pub root: GtkBox,
    name: Label,
    combo: DropDown,
    names: RefCell<Vec<String>>,
    status: Label,
    feedback: Label,
    button: Button,
    running: Cell<bool>,
    online: Cell<bool>,
    allowed: Cell<bool>,
    can_start: Cell<bool>,
    own_busy: Cell<bool>,
    capture: Label,
    capture_choice: Rc<Choice>,
    gate: Rc<Gate>,
}
impl Scripts {
    pub fn new(target: &str, context: &Context, gate: Rc<Gate>) -> Rc<Self> {
        let root = GtkBox::new(Orientation::Vertical, 7);
        let name = Label::new(None);
        name.set_max_width_chars(20);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        root.append(&name);
        let combo = DropDown::from_strings(&[]);
        combo.update_property(&[gtk::accessible::Property::Label("选择设备脚本")]);
        root.append(&combo);
        let status = Label::new(None);
        status.set_wrap(true);
        status.set_max_width_chars(20);
        root.append(&status);
        let button = Button::with_label("运行脚本");
        button.set_sensitive(false);
        root.append(&button);
        let feedback = Label::new(None);
        feedback.set_wrap(true);
        feedback.set_max_width_chars(24);
        feedback.set_visible(false);
        root.append(&feedback);
        let capture = Label::new(Some("采集档位 · 待连接"));
        capture.set_wrap(true);
        capture.set_max_width_chars(22);
        capture.add_css_class("dim-label");
        let capture_feedback = Label::new(None);
        capture_feedback.set_wrap(true);
        capture_feedback.set_max_width_chars(22);
        let capture_choice = Choice::new(
            target,
            Kind::CaptureProfile,
            &capture_feedback,
            context,
            gate.clone(),
        );
        capture_choice
            .widget
            .set_tooltip_text(Some("切换采集档位会重建会话；请先停止脚本。"));
        root.append(&capture_choice.widget);
        root.append(&capture);
        root.append(&capture_feedback);
        let scripts = Rc::new(Self {
            root,
            name,
            combo,
            names: Default::default(),
            status,
            feedback,
            button,
            running: Cell::new(false),
            online: Cell::new(false),
            allowed: Cell::new(false),
            can_start: Cell::new(false),
            own_busy: Cell::new(false),
            capture,
            capture_choice,
            gate,
        });
        scripts.button.connect_clicked({
            let weak=Rc::downgrade(&scripts);let target=target.to_owned();let context=context.clone();
            move |_|{
                let Some(s)=weak.upgrade() else{return;};let stopping=s.running.get();
                if !s.allowed.get()||(!stopping&&!s.can_start.get())||!s.gate.begin(&context){return;}
                let selected=s.names.borrow().get(s.combo.selected() as usize).cloned();s.own_busy.set(true);s.set_button();s.show_feedback("处理中…");
                let epoch=context.epoch.get();let lease=context.runtime.begin_interaction(Duration::from_secs(65));let client=context.client.clone();let token=context.cancellation.clone();let target=target.clone();
                let task=context.handle.spawn(async move{tokio::select!{_=token.cancelled()=>None,result=async{
                    // The daemon reads the script's geometry before opening
                    // its session; don't create a redundant preset capture.
                    if stopping{client.stop_script(&target).await}else if let Some(script)=selected{client.run_script(&target,&script).await}else{anyhow::bail!("未选择脚本")}
                }=>Some(result)}});
                let weak=Rc::downgrade(&s);let context=context.clone();let gate=s.gate.clone();
                glib::MainContext::default().spawn_local(async move{
                    let _lease=lease;let result=task.await;gate.end();let Some(s)=weak.upgrade() else{return;};s.own_busy.set(false);
                    if context.epoch.get()==epoch&&context.available.get(){match result{
                        Ok(Some(Ok(())))=>{s.running.set(!stopping);s.show_feedback("");s.status.set_text("请求已提交，正在同步…");},
                        Ok(Some(Err(error)))=>s.show_feedback(&format!("操作失败：{error}")),_=>s.show_feedback("操作已取消"),
                    }}
                    s.set_button();let _=context.wake.try_send(());
                });
            }
        });
        scripts
    }
    fn show_feedback(&self, text: &str) {
        self.feedback.set_text(text);
        self.feedback.set_visible(!text.is_empty());
    }
    fn set_button(&self) {
        self.button.set_label(if self.running.get() {
            "停止脚本"
        } else {
            "运行脚本"
        });
        let enabled = self.allowed.get() && !self.gate.busy.get();
        self.button
            .set_sensitive(enabled && (self.running.get() || self.can_start.get()));
        self.combo
            .set_sensitive(enabled && !self.running.get() && self.can_start.get());
    }
    pub fn unavailable(&self) {
        self.allowed.set(false);
        self.can_start.set(false);
        self.capture.set_text("采集档位 · 待同步");
        self.capture_choice.unavailable();
        self.set_button();
        self.status.set_text("服务不可用，状态待同步");
    }
    pub fn update(&self, device: &Device, snapshot: &Snapshot) {
        let session = snapshot.session(device);
        self.online.set(device.online());
        self.name
            .set_text(device.model.as_deref().unwrap_or(&device.serial));
        self.name.set_tooltip_text(Some(&device.serial));
        let active = snapshot
            .runs
            .iter()
            .find(|r| r.running && r.matches_device(device) && r.matches_session(session));
        let script_running = session.is_some_and(|s| s.script_active)
            || snapshot
                .runs
                .iter()
                .any(|r| r.running && r.matches_device(device));
        if let Some(session) = session {
            self.capture.set_text(&format!(
                "{} · {} FPS{}",
                session.capture.size_label(),
                session.capture.max_fps,
                if script_running {
                    "（运行中锁定）"
                } else {
                    ""
                }
            ));
        } else if device.online() && snapshot.sessions_available && snapshot.runs_available {
            self.capture.set_text("未开始采集 · 可选择档位");
        } else {
            self.capture.set_text("采集档位 · 待连接");
        }
        self.capture_choice.update(
            session.map(|s| s.capture.profile.as_str()),
            device.online()
                && snapshot.sessions_available
                && snapshot.runs_available
                && !script_running,
        );
        self.allowed
            .set(snapshot.runs_available && snapshot.sessions_available);
        self.can_start
            .set(snapshot.scripts_available && device.online() && !snapshot.scripts.is_empty());
        if self.own_busy.get() {
            self.set_button();
            return;
        }
        if *self.names.borrow() != snapshot.scripts {
            let selected = self
                .names
                .borrow()
                .get(self.combo.selected() as usize)
                .cloned();
            let refs = snapshot
                .scripts
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            self.combo.set_model(Some(&gtk::StringList::new(&refs)));
            self.combo.set_selected(
                selected
                    .and_then(|name| snapshot.scripts.iter().position(|n| *n == name))
                    .map_or(0, |i| i as u32),
            );
            *self.names.borrow_mut() = snapshot.scripts.clone();
        }
        if let Some(run) = active {
            if let Some(index) = run
                .name
                .as_ref()
                .and_then(|name| snapshot.scripts.iter().position(|n| n == name))
            {
                self.combo.set_selected(index as u32);
            }
            self.status.set_text(&format!(
                "{} · {}",
                if run.stalled {
                    "疑似卡顿"
                } else {
                    "运行中"
                },
                run.name.as_deref().unwrap_or("脚本")
            ));
        } else if !snapshot.runs_available {
            self.status.set_text("脚本状态暂不可用");
        } else if let Some(error) = snapshot
            .runs
            .iter()
            .find(|r| r.matches_device(device) && !r.running)
            .and_then(|r| r.error.as_deref())
        {
            self.status.set_text(&format!("已停止：{error}"));
        } else if !device.online() {
            self.status.set_text(device.state_label());
        } else if !snapshot.scripts_available {
            self.status.set_text("脚本列表暂不可用");
        } else {
            self.status.set_text("已停止");
        }
        self.running.set(active.is_some());
        self.set_button();
    }
}
