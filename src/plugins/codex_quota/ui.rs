use super::{
    config::Config,
    login,
    model::{date, now, remaining, Record},
    service::{Row, Service, Snapshot},
};
use crate::{
    core::{
        config::CardConfig,
        runtime::{RuntimeHandle, UserActivity},
    },
    plugins::PluginContext,
};
use crate::{
    model::card_model::{CardModel, CardState, CardValue},
    ui::metric_card::{CardLayout, CardStyleRegistry, MetricCard},
};
use gtk::prelude::*;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;
static SEQUENCE: AtomicU64 = AtomicU64::new(1);

struct Ui {
    metric: RefCell<MetricCard>,
    template: CardModel,
    compact: Cell<bool>,
    service: Arc<Service>,
    handle: tokio::runtime::Handle,
    runtime: RuntimeHandle,
    root: glib::WeakRef<gtk::Box>,
    dialog: RefCell<Option<Rc<Dialog>>>,
    reset_confirming: Cell<bool>,
}
struct Dialog {
    window: glib::WeakRef<gtk::Window>,
    rows: gtk::Box,
    views: RefCell<HashMap<String, AccountView>>,
    status: gtk::Label,
    add: gtk::Button,
    refresh: gtk::Button,
    restart: gtk::Button,
    stop: gtk::Button,
    code_box: gtk::Box,
    code: gtk::Label,
    url: RefCell<Option<String>>,
    login: RefCell<Option<CancellationToken>>,
    generation: Cell<u64>,
    styles: gtk::CssProvider,
    scope: String,
}
struct AccountView {
    frame: gtk::Frame,
    title: gtk::Label,
    badges: gtk::Label,
    quota: gtk::Label,
    summary: gtk::Label,
    footer: gtk::Label,
    switch: gtk::Button,
    manage: gtk::MenuButton,
    reset_details: gtk::Label,
    reset_cards: gtk::Box,
    reset_views: RefCell<HashMap<String, ResetCreditView>>,
    reset_refresh: gtk::Button,
}
struct ResetCreditView {
    row: gtk::Box,
    details: gtk::Label,
    use_button: gtk::Button,
}
fn reset_date(value: Option<i64>) -> String {
    value
        .and_then(|t| crate::core::time::format_local(t, "%Y-%m-%d %H:%M"))
        .unwrap_or_else(|| "未提供".into())
}
fn label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_max_width_chars(72);
    label.set_tooltip_text(Some(text));
    label
}
fn set_label(label: &gtk::Label, text: &str) {
    label.set_text(text);
    label.set_tooltip_text(Some(text));
}
fn quota_text(record: &Record) -> String {
    let mut text = Vec::new();
    if let Some(weekly) = record.weekly() {
        let reset = if weekly.reset_at.is_some_and(|time| time <= now()) {
            "等待确认重置".into()
        } else {
            format!("{}后重置", remaining(weekly.reset_at))
        };
        text.push(format!("周限 {:.0}% · {reset}", weekly.remaining));
    }
    if let Some(short) = record
        .windows
        .iter()
        .find(|w| w.label == "Codex" && w.seconds == 18000)
    {
        text.push(format!("5小时 {:.0}%", short.remaining));
    }
    if text.is_empty() {
        "额度暂无数据".into()
    } else {
        text.join("  /  ")
    }
}
fn summary(record: &Record) -> String {
    let expiry = record.reset_expiries.first().copied();
    format!(
        "订阅 {}  ·  重置卡 {}{}",
        date(record.subscription_until),
        record
            .reset_count
            .map(|n| format!("{n} 张"))
            .unwrap_or_else(|| "未知".into()),
        expiry
            .map(|n| format!("（{}到期）", date(Some(n))))
            .unwrap_or_default()
    )
}
fn footer(record: &Record) -> String {
    if let Some(error) = &record.error {
        let mut text = error.clone();
        if record.fetched_at > 0 {
            text.push_str(&format!(
                " · 保留{}分钟前数据",
                ((now() - record.fetched_at) / 60).max(0)
            ));
        }
        if record.retry_at > now() {
            text.push_str(&format!(" · {}秒后重试", record.retry_at - now()));
        }
        return text;
    }
    if record.fetched_at == 0 {
        return "等待获取额度".into();
    }
    let age = ((now() - record.fetched_at) / 60).max(0);
    let mut result = if age == 0 {
        "刚刚更新".into()
    } else {
        format!("{age} 分钟前更新")
    };
    let timestamp = now();
    let subscription = match record.subscription_until {
        Some(until) if until > timestamp => {
            let hours = (until - timestamp) / 3600;
            if hours == 0 {
                "不足1小时".into()
            } else if hours < 24 {
                format!("{hours}小时")
            } else {
                format!("{}天{}小时", hours / 24, hours % 24)
            }
        }
        Some(_) => "已到期".into(),
        None => "未知".into(),
    };
    result.push_str(&format!(" · 订阅剩余：{subscription}"));
    if record.details_error {
        result.push_str(" · 重置卡明细暂不可用");
    }
    result
}
pub fn build(
    context: &PluginContext,
    card: &CardConfig,
    config: Config,
) -> Result<crate::plugins::BuiltCard, String> {
    let cancel = context.cancellation.child_token();
    let service = Service::new(config, cancel.clone())?;
    let template = CardModel {
        id: card.id.clone(),
        title: card.title.clone(),
        subtitle: card.description.clone(),
        icon: card.icon.clone(),
        renderer: card.renderer,
        state: CardState::Loading,
        value: CardValue::Empty,
        tooltip: None,
        cached: false,
        columns_after: card.display.as_ref().and_then(|d| d.columns_after),
        columns: card.display.as_ref().and_then(|d| d.columns),
    };
    let registry = CardStyleRegistry::new(gtk::gdk::Display::default().ok_or("无法读取图形显示")?);
    let metric = MetricCard::new(
        &template,
        CardLayout {
            width: card.display.as_ref().and_then(|d| d.card_width),
            height: card
                .display
                .as_ref()
                .and_then(|d| d.card_height)
                .unwrap_or(1),
            fixed: card
                .display
                .as_ref()
                .and_then(|d| d.fixed_size)
                .unwrap_or(true),
        },
        card.display.as_ref(),
        registry,
    );
    let root = metric.card.clone();
    let refresh = metric.refresh_btn.clone();
    root.set_focusable(true);
    root.set_cursor_from_name(Some("pointer"));
    let ui = Rc::new(Ui {
        metric: RefCell::new(metric),
        template,
        compact: Cell::new(false),
        service: service.clone(),
        handle: context.handle.clone(),
        runtime: context.runtime.clone(),
        root: root.downgrade(),
        dialog: RefCell::new(None),
        reset_confirming: Cell::new(false),
    });
    let runtime_snapshot = context.runtime.snapshot();
    service
        .runtime_allowed
        .store(!runtime_snapshot.periodic_refresh_paused, Ordering::Relaxed);
    root.connect_map({
        let weak = Rc::downgrade(&ui);
        move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.service.card_visible.store(true, Ordering::Relaxed);
                ui.service.wake.notify_one();
            }
        }
    });
    root.connect_unmap({
        let weak = Rc::downgrade(&ui);
        move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.service.card_visible.store(false, Ordering::Relaxed);
                ui.service.wake.notify_one();
            }
        }
    });
    root.connect_css_classes_notify({
        let weak = Rc::downgrade(&ui);
        move |root| {
            if let Some(ui) = weak.upgrade() {
                let compact = root.has_css_class("compact-card");
                if ui.compact.replace(compact) != compact {
                    ui.metric.borrow_mut().set_compact(compact);
                }
            }
        }
    });
    let gesture = gtk::GestureClick::new();
    gesture.set_button(1);
    gesture.connect_released({
        let weak = Rc::downgrade(&ui);
        move |gesture, _, x, y| {
            let mut picked = gesture
                .widget()
                .and_then(|widget| widget.pick(x, y, gtk::PickFlags::DEFAULT));
            while let Some(widget) = picked {
                if widget.is::<gtk::Button>() || widget.is::<gtk::MenuButton>() {
                    return;
                }
                picked = widget.parent();
            }
            if let Some(ui) = weak.upgrade() {
                ui.open();
            }
        }
    });
    root.add_controller(gesture);
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed({
        let weak = Rc::downgrade(&ui);
        move |_, key, _, _| {
            if matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::space) {
                if let Some(ui) = weak.upgrade() {
                    ui.open();
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        }
    });
    root.add_controller(keys);
    refresh.connect_clicked({
        let weak = Rc::downgrade(&ui);
        move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.runtime.report_user_activity(UserActivity::ManualRefresh);
                let service = ui.service.clone();
                ui.handle.spawn(async move {
                    service.refresh(true).await;
                });
            }
        }
    });
    let mut updates = service.subscribe();
    let weak = Rc::downgrade(&ui);
    glib::MainContext::default().spawn_local(async move {
        loop {
            let Some(ui) = weak.upgrade() else { break };
            if ui.root.upgrade().is_none() {
                break;
            }
            let snapshot = updates.borrow_and_update().clone();
            ui.render_card(&snapshot);
            if let Some(dialog) = ui.dialog.borrow().clone() {
                dialog.render(&ui, &snapshot);
            }
            drop(ui);
            if updates.changed().await.is_err() {
                break;
            }
        }
    });
    let subscription = context.runtime.subscribe();
    let weak = Rc::downgrade(&ui);
    glib::MainContext::default().spawn_local(async move {
        while let Ok(snapshot) = subscription.recv().await {
            let Some(ui) = weak.upgrade() else { break };
            ui.service
                .runtime_allowed
                .store(!snapshot.periodic_refresh_paused, Ordering::Relaxed);
            ui.service.wake.notify_one();
        }
    });
    // Cheap local countdown projection; it never makes a network request.
    let weak = Rc::downgrade(&ui);
    glib::timeout_add_local(Duration::from_secs(30), move || {
        let Some(ui) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let snapshot = ui.service.snapshot();
        if ui.root.upgrade().is_some_and(|root| root.is_mapped()) {
            ui.render_card(&snapshot);
        }
        if let Some(dialog) = ui.dialog.borrow().clone() {
            dialog.render(&ui, &snapshot);
        }
        glib::ControlFlow::Continue
    });
    context.handle.spawn(service.run());
    Ok(crate::plugins::BuiltCard {
        widget: root.upcast(),
        controller: Some(ui),
    })
}
impl Drop for Ui {
    fn drop(&mut self) {
        self.service.cancellation.cancel();
        if let Some(window) = self
            .dialog
            .get_mut()
            .take()
            .and_then(|dialog| dialog.window.upgrade())
        {
            window.destroy();
        }
    }
}
impl Ui {
    fn render_card(&self, snapshot: &Snapshot) {
        let mut model = self.template.clone();
        model.subtitle = None;
        if let Some(row) = snapshot
            .rows
            .iter()
            .find(|r| r.is_default && r.record.weekly().is_some())
            .or_else(|| snapshot.rows.iter().find(|r| r.record.weekly().is_some()))
            .or_else(|| snapshot.rows.iter().find(|r| r.is_default))
            .or_else(|| snapshot.rows.first())
        {
            model.value = row
                .record
                .weekly()
                .map(|w| CardValue::Percentage(w.remaining))
                .unwrap_or(CardValue::Empty);
            model.cached = row.record.error.is_some() && row.record.fetched_at > 0;
            model.state = if row.record.weekly().is_some() {
                if model.cached {
                    CardState::Cached
                } else {
                    CardState::Normal
                }
            } else if row.record.error.is_some() {
                CardState::Error
            } else if snapshot.busy {
                CardState::Loading
            } else {
                CardState::Unavailable
            };
            let fallback = if row.is_default {
                ""
            } else {
                "（默认账号暂无额度）"
            };
            model.subtitle = Some(format!(
                "{}{fallback} · {} · {}",
                row.label,
                row.record
                    .weekly()
                    .map(|w| remaining(w.reset_at))
                    .unwrap_or_else(|| "暂无周限".into()),
                footer(&row.record)
            ));
            model.tooltip = Some(format!(
                "{}\n{}\n{}",
                quota_text(&row.record),
                summary(&row.record),
                footer(&row.record)
            ));
        } else {
            model.state = CardState::Unavailable;
            model.subtitle = Some("点击添加 Codex 账号".into());
            model.tooltip = Some(snapshot.message.clone());
        }
        let mut metric = self.metric.borrow_mut();
        metric.set_model(&model);
        metric.set_refresh_pending(snapshot.busy);
    }

    fn open(self: &Rc<Self>) {
        self.runtime.report_user_activity(UserActivity::Dialog);
        if let Some(window) = self
            .dialog
            .borrow()
            .as_ref()
            .and_then(|d| d.window.upgrade())
        {
            window.present();
            return;
        }
        let Some(parent) = self
            .root
            .upgrade()
            .and_then(|r| r.root())
            .and_then(|r| r.downcast::<gtk::Window>().ok())
        else {
            return;
        };
        let window = gtk::Window::builder()
            .title("Codex 账号")
            .transient_for(&parent)
            .modal(true)
            .destroy_with_parent(true)
            .default_width(680)
            .default_height(640)
            .build();
        window.set_titlebar(Some(&gtk::HeaderBar::new()));
        let scope = format!(
            "codex-quota-dialog-{}",
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        window.add_css_class(&scope);
        let styles = gtk::CssProvider::new();
        let display = gtk::prelude::WidgetExt::display(&window);
        gtk::style_context_add_provider_for_display(
            &display,
            &styles,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        for side in [0, 1, 2, 3] {
            match side {
                0 => body.set_margin_top(18),
                1 => body.set_margin_bottom(18),
                2 => body.set_margin_start(18),
                _ => body.set_margin_end(18),
            }
        }
        window.set_child(Some(&body));
        let rows = gtk::Box::new(gtk::Orientation::Vertical, 10);
        rows.set_valign(gtk::Align::Start);
        rows.set_vexpand(false);
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .min_content_height(400)
            .child(&rows)
            .build();
        body.append(&scroll);
        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_max_width_chars(72);
        body.append(&status);
        let code_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let code = gtk::Label::new(None);
        code.set_selectable(true);
        code.add_css_class("title-1");
        code_box.append(&code);
        let code_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let copy = gtk::Button::with_label("复制设备码");
        let browser = gtk::Button::with_label("打开登录页");
        let cancel = gtk::Button::with_label("取消添加");
        for button in [&copy, &browser, &cancel] {
            code_actions.append(button);
        }
        code_box.append(&code_actions);
        code_box.set_visible(false);
        body.append(&code_box);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let add = gtk::Button::with_label("添加账号（设备码）");
        let refresh = gtk::Button::with_label("刷新");
        actions.append(&add);
        actions.append(&refresh);
        let restart = gtk::Button::with_label("重启 Codex 后端");
        restart.set_tooltip_text(Some(
            "切换账号后重启常驻后端以加载新凭据；会中断正在执行的任务",
        ));
        actions.append(&restart);
        restart.connect_clicked({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(ui) = weak.upgrade() {
                    ui.confirm_daemon(true);
                }
            }
        });
        let stop = gtk::Button::with_label("停止 Codex 后端");
        stop.set_tooltip_text(Some(
            "停止常驻后端；会中断正在执行的任务，之后请手动打开 CLI",
        ));
        actions.append(&stop);
        stop.connect_clicked({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(ui) = weak.upgrade() {
                    ui.confirm_daemon(false);
                }
            }
        });
        let diagnostics = gtk::Button::with_label("复制诊断");
        actions.append(&diagnostics);
        diagnostics.connect_clicked({
            let weak = Rc::downgrade(self);
            move |button| {
                if let Some(ui) = weak.upgrade() {
                    button.clipboard().set_text(&ui.service.diagnostics());
                    ui.service
                        .notice("诊断已复制，不包含令牌、账号名称或私有路径".into());
                }
            }
        });
        body.append(&actions);
        let close = gtk::Button::with_label("关闭");
        close.set_halign(gtk::Align::End);
        body.append(&close);
        let dialog = Rc::new(Dialog {
            window: window.downgrade(),
            rows,
            views: RefCell::new(HashMap::new()),
            status,
            add: add.clone(),
            refresh: refresh.clone(),
            restart,
            stop,
            code_box,
            code: code.clone(),
            url: RefCell::new(None),
            login: RefCell::new(None),
            generation: Cell::new(0),
            styles: styles.clone(),
            scope,
        });
        *self.dialog.borrow_mut() = Some(dialog.clone());
        self.service.dialog_visible.store(true, Ordering::Relaxed);
        self.service.wake.notify_one();
        let lease = Rc::new(RefCell::new(Some(
            self.runtime.begin_interaction(Duration::from_secs(300)),
        )));
        window.connect_destroy({
            let weak = Rc::downgrade(self);
            let dialog = dialog.clone();
            move |_| {
                dialog.cancel_login();
                gtk::style_context_remove_provider_for_display(&display, &styles);
                lease.borrow_mut().take();
                if let Some(ui) = weak.upgrade() {
                    ui.dialog.borrow_mut().take();
                    ui.service.dialog_visible.store(false, Ordering::Relaxed);
                    ui.service.wake.notify_one();
                }
            }
        });
        window.connect_close_request(|w| {
            w.destroy();
            glib::Propagation::Stop
        });
        close.connect_clicked({
            let weak = window.downgrade();
            move |_| {
                if let Some(w) = weak.upgrade() {
                    w.destroy();
                }
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed({
            let weak = window.downgrade();
            move |_, key, _, _| {
                if key == gtk::gdk::Key::Escape {
                    if let Some(w) = weak.upgrade() {
                        w.destroy();
                    }
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        });
        window.add_controller(keys);
        add.connect_clicked({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(ui) = weak.upgrade() {
                    ui.start_login(None);
                }
            }
        });
        refresh.connect_clicked({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(ui) = weak.upgrade() {
                    let service = ui.service.clone();
                    ui.handle.spawn(async move {
                        service.refresh(true).await;
                    });
                }
            }
        });
        copy.connect_clicked(move |b| b.clipboard().set_text(&code.text()));
        browser.connect_clicked({
            let dialog = dialog.clone();
            move |_| {
                if let (Some(url), Some(parent)) =
                    (dialog.url.borrow().clone(), dialog.window.upgrade())
                {
                    glib::MainContext::default().spawn_local(async move {
                        let _ = gtk::UriLauncher::new(&url)
                            .launch_future(Some(&parent))
                            .await;
                    });
                }
            }
        });
        cancel.connect_clicked({
            let weak = Rc::downgrade(self);
            let dialog = dialog.clone();
            move |_| {
                dialog.cancel_login();
                if let Some(ui) = weak.upgrade() {
                    ui.service.notice("已取消添加账号".into());
                }
            }
        });
        dialog.render(self, &self.service.snapshot());
        window.present();
        let service = self.service.clone();
        self.handle.spawn(async move {
            service.refresh(false).await;
        });
    }
    fn confirm_daemon(self: &Rc<Self>, restart: bool) {
        if self.service.snapshot().busy {
            return;
        }
        let Some(parent) = self
            .dialog
            .borrow()
            .as_ref()
            .and_then(|d| d.window.upgrade())
        else {
            return;
        };
        let (message, detail, confirm) = if restart {
            (
                "重启 Codex 常驻后端？",
                "后端会先等待运行中的任务结束（按 Codex 配置，默认最多 60 秒），超时仍会中断。重启后使用已保存的登录凭据；后端未运行时不会自动启动。",
                "确认重启",
            )
        } else {
            (
                "停止 Codex 常驻后端？",
                "会中断连接到此后端的所有 CLI 和窗口中正在执行的任务。只停止后端，不会自动启动。之后请手动打开 CLI 以读取已保存的登录凭据。",
                "确认停止",
            )
        };
        let alert = gtk::AlertDialog::builder()
            .message(message)
            .detail(detail)
            .buttons(["取消", confirm])
            .cancel_button(0)
            .default_button(0)
            .build();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if alert.choose_future(Some(&parent)).await == Ok(1) && parent.is_visible() {
                if let Some(ui) = weak.upgrade() {
                    let service = ui.service.clone();
                    ui.handle.spawn(async move {
                        if restart {
                            service.restart_daemon().await;
                        } else {
                            service.stop_daemon().await;
                        }
                    });
                }
            }
        });
    }
    fn start_login(self: &Rc<Self>, replacing: Option<String>) {
        let Some(dialog) = self.dialog.borrow().clone() else {
            return;
        };
        if dialog.login.borrow().is_some() {
            return;
        }
        let token = self.service.cancellation.child_token();
        let generation = dialog.generation.get() + 1;
        dialog.generation.set(generation);
        *dialog.login.borrow_mut() = Some(token.clone());
        dialog.status.set_text("正在获取设备码…");
        dialog.code_box.set_visible(false);
        dialog.render(self, &self.service.snapshot());
        let (events, receiver) = async_channel::bounded(4);
        let service = self.service.clone();
        self.handle
            .spawn(login::run(service, replacing, token, events));
        let weak = Rc::downgrade(self);
        let weak_dialog = Rc::downgrade(&dialog);
        glib::MainContext::default().spawn_local(async move {
            while let Ok(event) = receiver.recv().await {
                let (Some(ui), Some(dialog)) = (weak.upgrade(), weak_dialog.upgrade()) else {
                    break;
                };
                if dialog.generation.get() != generation || dialog.window.upgrade().is_none() {
                    break;
                }
                match event {
                    login::Event::Code(code, url) => {
                        dialog.code.set_text(&code);
                        *dialog.url.borrow_mut() = Some(url);
                        dialog.code_box.set_visible(true);
                        dialog
                            .status
                            .set_text("复制设备码，打开登录页完成授权；4 分钟内有效。");
                    }
                    login::Event::Finished(result) => {
                        dialog.login.borrow_mut().take();
                        dialog.code_box.set_visible(false);
                        dialog.code.set_text("");
                        dialog.url.borrow_mut().take();
                        ui.service.notice(result.unwrap_or_else(|e| e));
                        let service = ui.service.clone();
                        ui.handle.spawn(async move {
                            service.refresh(false).await;
                        });
                        break;
                    }
                }
            }
        });
    }
    fn rename(self: &Rc<Self>, id: String, current: &str) {
        let Some(parent) = self
            .dialog
            .borrow()
            .as_ref()
            .and_then(|d| d.window.upgrade())
        else {
            return;
        };
        let window = gtk::Window::builder()
            .title("重命名账号")
            .transient_for(&parent)
            .modal(true)
            .destroy_with_parent(true)
            .default_width(360)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        let entry = gtk::Entry::new();
        entry.set_text(current);
        entry.set_max_length(80);
        body.append(&entry);
        let save = gtk::Button::with_label("保存");
        body.append(&save);
        window.set_child(Some(&body));
        save.connect_clicked({
            let weak = window.downgrade();
            let service = self.service.clone();
            let handle = self.handle.clone();
            move |_| {
                let label = entry.text().to_string();
                if label.trim().is_empty() {
                    return;
                }
                let id = id.clone();
                let service = service.clone();
                handle.spawn(async move {
                    service.rename(id, label).await;
                });
                if let Some(w) = weak.upgrade() {
                    w.destroy();
                }
            }
        });
        window.present();
    }
    fn confirm_reset(self: &Rc<Self>, id: String, credit_id: String) {
        if self.reset_confirming.get() || self.service.snapshot().busy {
            return;
        }
        let Some(parent) = self
            .dialog
            .borrow()
            .as_ref()
            .and_then(|d| d.window.upgrade())
        else {
            return;
        };
        let Some(row) = self
            .service
            .snapshot()
            .rows
            .into_iter()
            .find(|r| r.id == id)
        else {
            return;
        };
        let threshold = self.service.store.config.reset_below_percent;
        if !row.record.can_use_reset(threshold) {
            self.service.notice(format!(
                "周限剩余低于 {threshold}% 才能使用重置卡；请先刷新额度"
            ));
            return;
        }
        let retry = row.pending_reset.is_some();
        let attempt = if let Some(attempt) = row.pending_reset {
            if attempt.credit.id != credit_id {
                self.service
                    .notice("请先确认上次重置结果，暂不能使用其他卡片".into());
                return;
            }
            attempt
        } else {
            let Some(credit) = row
                .record
                .reset_credits
                .iter()
                .find(|c| c.id == credit_id && c.expires_at.is_none_or(|t| t > now()))
                .cloned()
            else {
                self.service.notice("请先展开并刷新重置卡明细".into());
                return;
            };
            match super::reset::Attempt::new(row.record.identity, credit) {
                Ok(attempt) => attempt,
                Err(error) => {
                    self.service.notice(error);
                    return;
                }
            }
        };
        let expires = attempt
            .credit
            .expires_at
            .map(|t| reset_date(Some(t)))
            .unwrap_or_else(|| "无到期时间".into());
        let alert = gtk::AlertDialog::builder()
            .message(if retry {
                "重试上次重置操作？"
            } else {
                "使用这张重置卡？"
            })
            .detail(format!(
                "账号：{}\n领取：{}\n到期：{}\n{}",
                row.label,
                reset_date(attempt.credit.granted_at),
                expires,
                if retry {
                    "沿用上次操作标识和同一张卡，不会改用下一张。"
                } else {
                    "将消耗所选的 1 张卡；提交前会重新检查周限剩余额度。"
                }
            ))
            .buttons([
                "取消",
                if retry {
                    "重试原操作"
                } else {
                    "确认使用"
                },
            ])
            .cancel_button(0)
            .default_button(0)
            .build();
        self.reset_confirming.set(true);
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let chosen = alert.choose_future(Some(&parent)).await;
            if let Some(ui) = weak.upgrade() {
                ui.reset_confirming.set(false);
                if chosen == Ok(1) && parent.is_visible() {
                    let service = ui.service.clone();
                    ui.handle.spawn(async move {
                        service.consume_reset(id, attempt).await;
                    });
                }
            }
        });
    }
    fn remove(self: &Rc<Self>, id: String) {
        let Some(parent) = self
            .dialog
            .borrow()
            .as_ref()
            .and_then(|d| d.window.upgrade())
        else {
            return;
        };
        let alert = gtk::AlertDialog::builder()
            .message("从账号列表移除？")
            .detail("可以保留凭据，或同时删除插件托管的本地凭据。不会撤销服务端授权；当前登录账号需先切换后再移除。外部凭据只允许移除列表。")
            .buttons(["取消", "仅移除列表", "移除并删除凭据"])
            .cancel_button(0)
            .default_button(0)
            .build();
        let service = self.service.clone();
        let handle = self.handle.clone();
        glib::MainContext::default().spawn_local(async move {
            if let Ok(choice @ (1 | 2)) = alert.choose_future(Some(&parent)).await {
                handle.spawn(async move {
                    service.remove(id, choice == 2).await;
                });
            }
        });
    }
}
impl Dialog {
    fn cancel_login(&self) {
        self.generation.set(self.generation.get() + 1);
        if let Some(token) = self.login.borrow_mut().take() {
            token.cancel();
        }
        self.code_box.set_visible(false);
        self.code.set_text("");
        self.url.borrow_mut().take();
    }
    fn render(&self, ui: &Rc<Ui>, snapshot: &Snapshot) {
        let login = self.login.borrow().is_some();
        let busy = login || snapshot.busy;
        if !login {
            self.status.set_text(if snapshot.message.is_empty() {
                "订阅截止为当前周期；刷新保留失败冷却；切换会先检查授权。"
            } else {
                &snapshot.message
            });
        }
        self.add.set_sensitive(!busy && snapshot.rows.len() < 12);
        self.refresh.set_sensitive(!busy);
        self.restart.set_sensitive(!busy);
        self.stop.set_sensitive(!busy);
        let mut views = self.views.borrow_mut();
        let removed: Vec<String> = views
            .keys()
            .filter(|id| !snapshot.rows.iter().any(|r| &r.id == *id))
            .cloned()
            .collect();
        for id in removed {
            if let Some(view) = views.remove(&id) {
                self.rows.remove(&view.frame);
            }
        }
        let mut css = String::new();
        for row in &snapshot.rows {
            if !views.contains_key(&row.id) {
                let view = AccountView::new(ui, row);
                self.rows.append(&view.frame);
                views.insert(row.id.clone(), view);
            }
            let view = &views[&row.id];
            set_label(&view.title, &row.label);
            set_label(
                &view.badges,
                &[
                    row.record.plan.as_str(),
                    if row.is_default { "默认" } else { "" },
                    if row.active { "CLI 凭据" } else { "" },
                ]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · "),
            );
            set_label(&view.quota, &quota_text(&row.record));
            set_label(&view.summary, &summary(&row.record));
            view.summary.set_tooltip_text(Some(&format!(
                "订阅截止：{}\n重置卡最近到期：{}",
                date(row.record.subscription_until),
                date(row.record.reset_expiries.first().copied())
            )));
            set_label(&view.footer, &footer(&row.record));
            view.render_resets(ui, row, busy);
            let using = row.active && row.is_default;
            view.switch.set_label(if using { "已选择" } else { "切换" });
            view.switch.set_sensitive(!busy && !using);
            view.manage.set_sensitive(!busy);
            let fraction = row
                .record
                .weekly()
                .map(|w| w.remaining.clamp(0.0, 100.0))
                .unwrap_or(0.0);
            let color = if fraction <= 10.0 {
                "rgba(224,61,61,0.13)"
            } else if fraction <= 25.0 {
                "rgba(230,158,41,0.13)"
            } else {
                "rgba(51,168,110,0.13)"
            };
            css.push_str(&format!(".{} .codex-account-{} {{background-image:linear-gradient(to right,{color} 0%,{color} {fraction:.3}%,transparent {fraction:.3}%,transparent 100%);}}\n",self.scope,row.id));
        }
        self.styles.load_from_data(&css);
    }
}
impl AccountView {
    fn render_resets(&self, ui: &Rc<Ui>, account: &Row, busy: bool) {
        let threshold = ui.service.store.config.reset_below_percent;
        let quota_allowed = account.record.can_use_reset(threshold);
        let hint = match account.record.weekly() {
            Some(window) => format!(
                "周限剩余 {:.2}% · 低于 {threshold}% 才可使用",
                window.remaining
            ),
            None => "额度未知，请先刷新额度；暂不能使用重置卡".into(),
        };
        set_label(&self.reset_details, &hint);
        self.reset_refresh.set_sensitive(
            !busy && account.record.retry_at.max(account.record.details_retry_at) <= now(),
        );
        let mut credits: Vec<_> = account
            .record
            .sorted_credits()
            .into_iter()
            .cloned()
            .collect();
        if let Some(pending) = &account.pending_reset {
            if !credits.iter().any(|c| c.id == pending.credit.id) {
                credits.push(pending.credit.clone());
            }
        }
        credits.sort_by(|a, b| {
            (
                a.expires_at.unwrap_or(i64::MAX),
                a.granted_at.unwrap_or(i64::MAX),
                &a.id,
            )
                .cmp(&(
                    b.expires_at.unwrap_or(i64::MAX),
                    b.granted_at.unwrap_or(i64::MAX),
                    &b.id,
                ))
        });
        let mut views = self.reset_views.borrow_mut();
        views.retain(|id, view| {
            if credits.iter().any(|c| &c.id == id) {
                true
            } else {
                self.reset_cards.remove(&view.row);
                false
            }
        });
        if credits.is_empty() {
            set_label(
                &self.reset_details,
                &format!(
                    "{hint}\n{}",
                    if account.record.reset_count == Some(0) {
                        "暂无可用重置卡"
                    } else {
                        "展开时获取明细，也可点击刷新"
                    }
                ),
            );
        }
        let cooldown = account
            .reset_retry_at
            .max(account.record.retry_at)
            .max(account.record.details_retry_at);
        let mut previous: Option<gtk::Box> = None;
        for (index, credit) in credits.iter().enumerate() {
            let view = views.entry(credit.id.clone()).or_insert_with(|| {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                row.add_css_class("card");
                let details = label("");
                details.add_css_class("caption");
                details.set_margin_top(6);
                details.set_margin_bottom(6);
                details.set_margin_start(8);
                row.append(&details);
                let use_button = gtk::Button::with_label("使用");
                use_button.add_css_class("flat");
                use_button.set_valign(gtk::Align::Center);
                use_button.set_margin_end(6);
                row.append(&use_button);
                use_button.connect_clicked({
                    let weak = Rc::downgrade(ui);
                    let account_id = account.id.clone();
                    let credit_id = credit.id.clone();
                    move |_| {
                        if let Some(ui) = weak.upgrade() {
                            ui.confirm_reset(account_id.clone(), credit_id.clone());
                        }
                    }
                });
                self.reset_cards.append(&row);
                ResetCreditView {
                    row,
                    details,
                    use_button,
                }
            });
            self.reset_cards
                .reorder_child_after(&view.row, previous.as_ref());
            previous = Some(view.row.clone());
            let pending = account
                .pending_reset
                .as_ref()
                .is_some_and(|a| a.credit.id == credit.id);
            let expired = credit.expires_at.is_some_and(|t| t <= now());
            let expires = credit
                .expires_at
                .map(|t| reset_date(Some(t)))
                .unwrap_or_else(|| "无到期时间".into());
            set_label(
                &view.details,
                &format!(
                    "{} · 到期：{}{}\n领取：{}",
                    index + 1,
                    expires,
                    if pending {
                        " · 结果待确认"
                    } else if expired {
                        " · 已过期"
                    } else {
                        ""
                    },
                    reset_date(credit.granted_at)
                ),
            );
            view.use_button
                .set_label(if pending { "重试" } else { "使用" });
            let pending_blocks = account.pending_reset.is_some() && !pending;
            view.use_button.set_sensitive(
                !busy
                    && quota_allowed
                    && cooldown <= now()
                    && !pending_blocks
                    && (!expired || pending),
            );
            view.use_button.set_tooltip_text(Some(&if !quota_allowed {
                format!("周限剩余额度不低于 {threshold}% 或未知，禁止使用")
            } else if pending_blocks {
                "请先确认上次操作结果".into()
            } else if cooldown > now() {
                format!("操作冷却中，{}秒后可重试", cooldown - now())
            } else if expired && !pending {
                "该卡已过期".into()
            } else if pending {
                "沿用上次操作标识和同一张卡重试；仍会重新检查额度".into()
            } else {
                "使用这张卡；提交前重新检查实时额度".into()
            }));
        }
    }
    fn new(ui: &Rc<Ui>, row: &Row) -> Self {
        let frame = gtk::Frame::new(None);
        frame.add_css_class("card");
        frame.add_css_class(&format!("codex-account-{}", row.id));
        frame.set_valign(gtk::Align::Start);
        frame.set_vexpand(false);
        frame.set_overflow(gtk::Overflow::Hidden);
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        content.set_margin_top(12);
        content.set_margin_bottom(12);
        content.set_margin_start(14);
        content.set_margin_end(14);
        frame.set_child(Some(&content));
        let info = gtk::Box::new(gtk::Orientation::Vertical, 5);
        info.set_hexpand(true);
        content.append(&info);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = label(&row.label);
        title.add_css_class("heading");
        title.set_width_chars(1);
        title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        header.append(&title);
        let badges = gtk::Label::new(None);
        badges.add_css_class("caption");
        badges.add_css_class("dim-label");
        header.append(&badges);
        info.append(&header);
        let quota = label("");
        info.append(&quota);
        let summary = label("");
        summary.add_css_class("caption");
        let reset_expander = gtk::Expander::new(None);
        reset_expander.set_label_widget(Some(&summary));
        reset_expander.set_hexpand(true);
        info.append(&reset_expander);
        let reset_box = gtk::Box::new(gtk::Orientation::Vertical, 5);
        reset_box.set_margin_start(18);
        reset_box.set_margin_top(4);
        let reset_details = label("");
        reset_details.add_css_class("caption");
        reset_box.append(&reset_details);
        let reset_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let reset_refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
        reset_refresh.add_css_class("flat");
        reset_refresh.set_tooltip_text(Some("刷新重置卡明细"));
        reset_actions.append(&reset_refresh);
        reset_box.append(&reset_actions);
        let reset_cards = gtk::Box::new(gtk::Orientation::Vertical, 4);
        reset_box.append(&reset_cards);
        reset_expander.set_child(Some(&reset_box));
        reset_expander.connect_expanded_notify({
            let weak = Rc::downgrade(ui);
            let id = row.id.clone();
            move |expander| {
                if expander.is_expanded() {
                    if let Some(ui) = weak.upgrade() {
                        let service = ui.service.clone();
                        let id = id.clone();
                        ui.handle.spawn(async move {
                            service.refresh_reset_details(id).await;
                        });
                    }
                }
            }
        });
        reset_refresh.connect_clicked({
            let weak = Rc::downgrade(ui);
            let id = row.id.clone();
            move |_| {
                if let Some(ui) = weak.upgrade() {
                    let service = ui.service.clone();
                    let id = id.clone();
                    ui.handle.spawn(async move {
                        service.refresh_reset_details(id).await;
                    });
                }
            }
        });
        let footer = label("");
        footer.add_css_class("caption");
        footer.add_css_class("dim-label");
        info.append(&footer);
        let switch = gtk::Button::with_label("切换");
        switch.add_css_class("suggested-action");
        switch.set_valign(gtk::Align::Center);
        content.append(&switch);
        switch.connect_clicked({
            let weak = Rc::downgrade(ui);
            let id = row.id.clone();
            move |_| {
                if let Some(ui) = weak.upgrade() {
                    let service = ui.service.clone();
                    let id = id.clone();
                    ui.handle.spawn(async move {
                        service.switch(id).await;
                    });
                }
            }
        });
        let manage = gtk::MenuButton::new();
        manage.set_icon_name("view-more-symbolic");
        manage.set_valign(gtk::Align::Center);
        manage.add_css_class("flat");
        manage.set_tooltip_text(Some("管理账号"));
        content.append(&manage);
        let popover = gtk::Popover::new();
        let actions = gtk::Box::new(gtk::Orientation::Vertical, 4);
        for (name, action) in [("重命名", 0), ("重新授权", 1), ("移除账号", 2)] {
            let button = gtk::Button::with_label(name);
            button.add_css_class("flat");
            actions.append(&button);
            button.connect_clicked({
                let weak = Rc::downgrade(ui);
                let id = row.id.clone();
                let popover = popover.downgrade();
                move |_| {
                    if let Some(popover) = popover.upgrade() {
                        popover.popdown();
                    }
                    if let Some(ui) = weak.upgrade() {
                        match action {
                            0 => {
                                let current = ui
                                    .service
                                    .snapshot()
                                    .rows
                                    .into_iter()
                                    .find(|r| r.id == id)
                                    .map(|r| r.label)
                                    .unwrap_or_default();
                                ui.rename(id.clone(), &current)
                            }
                            1 => ui.start_login(Some(id.clone())),
                            _ => ui.remove(id.clone()),
                        }
                    }
                }
            });
        }
        popover.set_child(Some(&actions));
        manage.set_popover(Some(&popover));
        Self {
            frame,
            title,
            badges,
            quota,
            summary,
            footer,
            switch,
            manage,
            reset_details,
            reset_cards,
            reset_views: RefCell::new(HashMap::new()),
            reset_refresh,
        }
    }
}
