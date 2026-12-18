//! Device-service page. The backend lifecycle, metadata refresh and preview
//! workers have independent ownership and cancellation boundaries.
use super::{
    backend,
    config::{CardConfig, PageConfig as ScrcpyForgeConfig},
    controls, events, live, preview,
    service::{Client, Device, SessionMetrics, SessionState, Snapshot},
};
use crate::core::runtime::{RuntimeHandle, WorkLevel};
use futures_util::StreamExt;
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, FlowBox, Label, Orientation, Picture};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewMode {
    Full,
    Reduced,
    MetadataOnly,
    Stopped,
}
fn preview_mode(level: WorkLevel, periodic_refresh_paused: bool) -> PreviewMode {
    if periodic_refresh_paused {
        return PreviewMode::Stopped;
    }
    match level {
        WorkLevel::Full => PreviewMode::Full,
        WorkLevel::Reduced => PreviewMode::Reduced,
        WorkLevel::Minimal => PreviewMode::MetadataOnly,
        WorkLevel::Suspended => PreviewMode::Stopped,
    }
}
fn current_mode(runtime: &RuntimeHandle) -> PreviewMode {
    let s = runtime.snapshot();
    preview_mode(s.work_level, s.periodic_refresh_paused)
}
fn retry_delay(base: u64, failures: u32) -> Duration {
    Duration::from_secs(base.saturating_mul(1u64 << failures.min(5)).clamp(1, 300))
}
fn wake(tx: &async_channel::Sender<()>) {
    let _ = tx.try_send(());
}
fn cancel_preview(slot: &Rc<RefCell<Option<CancellationToken>>>) {
    if let Some(token) = slot.borrow_mut().take() {
        token.cancel();
    }
}

type Views = Rc<RefCell<HashMap<String, DevicePairWidgets>>>;
struct BuildContext {
    client: Client,
    handle: tokio::runtime::Handle,
    runtime: RuntimeHandle,
    token: CancellationToken,
    backend: Rc<backend::Backend>,
    wake: async_channel::Sender<()>,
    controls: controls::Context,
    views: Views,
    inventory_summary: Label,
    streams: Rc<RefCell<live::Streams>>,
    events: Rc<RefCell<events::Feed>>,
    preview_cancel: Rc<RefCell<Option<CancellationToken>>>,
}

pub fn build(
    handle: tokio::runtime::Handle,
    cfg: ScrcpyForgeConfig,
    runtime: RuntimeHandle,
    application: CancellationToken,
) -> anyhow::Result<gtk::ScrolledWindow> {
    let client = Client::new(&cfg)?;
    let token = application.child_token();
    let backend = backend::Backend::for_config(&cfg);
    let mut cards = if cfg.cards.is_empty() {
        default_cards()
    } else {
        cfg.cards.clone()
    };
    cards.retain(|c| c.enabled);
    cards.sort_by_key(|c| c.order);
    let flow = FlowBox::new();
    flow.set_selection_mode(gtk::SelectionMode::None);
    flow.set_min_children_per_line(1);
    flow.set_max_children_per_line(cfg.columns.max(1));
    flow.set_homogeneous(false);
    flow.set_row_spacing(6);
    flow.set_column_spacing(6);
    flow.set_margin_top(4);
    flow.set_margin_bottom(4);
    flow.set_margin_start(4);
    flow.set_margin_end(4);
    flow.set_halign(Align::Center);
    flow.set_valign(Align::Start);
    let notice = Label::new(None);
    notice.set_wrap(true);
    notice.set_margin_start(8);
    notice.set_margin_end(8);
    notice.add_css_class("settings-desc");
    notice.set_visible(false);
    let inventory_summary = Label::new(Some("设备：待同步"));
    inventory_summary.set_halign(Align::Start);
    inventory_summary.set_wrap(true);
    inventory_summary.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    inventory_summary.add_css_class("dim-label");
    let root = GtkBox::new(Orientation::Vertical, 0);
    root.append(&notice);
    root.append(&flow);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&root));
    let (refresh_tx, refresh_rx) = async_channel::bounded::<()>(1);
    let (health_tx, health_rx) = async_channel::bounded::<()>(1);
    let available = Rc::new(Cell::new(false));
    let epoch = Rc::new(Cell::new(0_u64));
    let controls = controls::Context {
        client: client.clone(),
        handle: handle.clone(),
        runtime: runtime.clone(),
        cancellation: token.clone(),
        wake: refresh_tx.clone(),
        available,
        epoch,
    };
    let context = Rc::new(BuildContext {
        client: client.clone(),
        handle: handle.clone(),
        runtime: runtime.clone(),
        token: token.clone(),
        backend: backend.clone(),
        wake: refresh_tx.clone(),
        controls,
        views: Default::default(),
        inventory_summary,
        streams: Default::default(),
        events: Default::default(),
        preview_cancel: Default::default(),
    });
    let mut widgets = None;
    let mut devices_cfg = None;
    let mut scripts_cfg = None;
    for card in cards {
        match card.role.as_str() {
            "backend" => {
                let view = backend::Widgets::new(
                    &cfg,
                    &backend,
                    client.clone(),
                    handle.clone(),
                    application.clone(),
                );
                let shell = shell(&card, &cfg);
                let row = GtkBox::new(Orientation::Horizontal, 8);
                row.append(&view.status);
                row.append(&view.toggle);
                shell.body.append(&row);
                shell.body.append(&view.web);
                shell.body.append(&context.inventory_summary);
                shell.body.append(&view.connect);
                super::pairing::attach(
                    &view.connect,
                    client.clone(),
                    handle.clone(),
                    runtime.clone(),
                    token.clone(),
                    refresh_tx.clone(),
                    backend.available.clone(),
                );
                flow.append(&shell.root);
                widgets = Some(view);
            }
            "devices" => devices_cfg = Some(card),
            "scripts" => scripts_cfg = Some(card),
            _ => {}
        }
    }
    // Visibility and work-level changes cancel data work immediately. Merely
    // moving between tabs is not a reason to stop the application-owned daemon.
    flow.connect_map({
        let refresh = refresh_tx.clone();
        let health = health_tx.clone();
        move |_| {
            wake(&refresh);
            wake(&health);
        }
    });
    flow.connect_unmap({
        let context = context.clone();
        let health = health_tx.clone();
        move |_| {
            cancel_preview(&context.preview_cancel);
            context.streams.borrow_mut().stop();
            context.events.borrow_mut().stop();
            release_textures(&context.views);
            wake(&context.wake);
            wake(&health);
        }
    });
    flow.connect_destroy({
        let token = token.clone();
        let refresh = refresh_tx.clone();
        let health = health_tx.clone();
        move |_| {
            token.cancel();
            refresh.close();
            health.close();
        }
    });
    scroll.vadjustment().connect_value_changed({
        let refresh = refresh_tx.clone();
        move |_| wake(&refresh)
    });
    scroll.vadjustment().connect_changed({
        let refresh = refresh_tx.clone();
        move |_| wake(&refresh)
    });
    // Forward only meaningful policy transitions, not every battery/clock tick.
    let mode_rx = runtime.subscribe();
    let backend_rx = backend.subscribe();
    glib::MainContext::default().spawn_local({
        let context=context.clone();let health=health_tx.clone();
        async move {
            let mut previous=current_mode(&context.runtime);
            loop {
                tokio::select! {
                    _ = context.token.cancelled() => break,
                    result = mode_rx.recv() => {
                        if result.is_err() { break; }
                        let mode = current_mode(&context.runtime);
                        if mode != previous {
                            previous=mode;
                            cancel_preview(&context.preview_cancel);
                            context.streams.borrow_mut().stop();
                            wake(&context.wake);
                            wake(&health);
                        }
                    },
                    result = backend_rx.recv() => {
                        if result.is_err() { break; }
                        if !context.backend.available.get() {
                            cancel_preview(&context.preview_cancel);
                            context.streams.borrow_mut().stop();
                            if context.controls.available.replace(false) {
                                context.controls.epoch.set(context.controls.epoch.get().wrapping_add(1));
                            }
                        }
                        wake(&context.wake);
                        wake(&health);
                    }
                }
            }
        }
    });
    start_health_loop(
        flow.downgrade(),
        context.clone(),
        widgets,
        cfg.is_local(),
        cfg.health_interval_seconds,
        health_rx,
    );
    start_refresh_loop(
        PageProjection {
            flow: flow.downgrade(),
            scroll: scroll.downgrade(),
            notice: notice.downgrade(),
            cfg,
            devices_cfg,
            scripts_cfg,
        },
        context,
        refresh_rx,
    );
    Ok(scroll)
}

fn start_health_loop(
    flow: glib::WeakRef<FlowBox>,
    context: Rc<BuildContext>,
    widgets: Option<backend::Widgets>,
    local: bool,
    base: u64,
    rx: async_channel::Receiver<()>,
) {
    glib::MainContext::default().spawn_local(async move{
        let mut failures=0_u32;
        'outer:loop{
            let Some(widget)=flow.upgrade()else{break;};let mapped=widget.is_mapped();drop(widget);let mode=current_mode(&context.runtime);
            if let Some(w)=&widgets{w.sync(&context.backend,local);}
            if mapped&&mode!=PreviewMode::Stopped&&context.backend.should_probe(){
                let epoch=context.backend.epoch.get();let client=context.client.clone();let mut task=context.handle.spawn(async move{client.health_info().await});
                let result=loop {tokio::select!{
                    _=context.token.cancelled()=>{task.abort();break 'outer;},
                    result=&mut task=>break result,
                    event=rx.recv()=>{
                        if event.is_err(){task.abort();break 'outer;}
                        let interrupted = !flow.upgrade().is_some_and(|w|w.is_mapped())
                            || current_mode(&context.runtime)==PreviewMode::Stopped
                            || context.backend.epoch.get()!=epoch || !context.backend.should_probe();
                        if interrupted {task.abort();continue 'outer;}
                    },
                }};
                let health=result.unwrap_or(None);failures=if health.is_some(){0}else{failures.saturating_add(1)};
                context.backend.apply_probe(epoch,health);
                if let Some(w)=&widgets{w.sync(&context.backend,local);}
            }
            let delay=if !mapped||mode==PreviewMode::Stopped||!context.backend.should_probe(){Duration::from_secs(3600)}else{retry_delay(match mode{PreviewMode::Full=>base,PreviewMode::Reduced=>base.saturating_mul(3),_=>base.saturating_mul(4)},failures)};
            tokio::select!{_=context.token.cancelled()=>break,_=glib::timeout_future(delay)=>{},event=rx.recv()=>if event.is_err(){break;}}
        }
    });
}

fn active_mode(flow: &glib::WeakRef<FlowBox>, context: &BuildContext) -> Option<PreviewMode> {
    let mode = current_mode(&context.runtime);
    (context.backend.available.get()
        && !context.token.is_cancelled()
        && mode != PreviewMode::Stopped
        && flow.upgrade().is_some_and(|w| w.is_mapped()))
    .then_some(mode)
}
fn make_unavailable(context: &BuildContext) {
    if context.controls.available.replace(false) {
        context
            .controls
            .epoch
            .set(context.controls.epoch.get().wrapping_add(1));
    }
    for pair in context.views.borrow().values() {
        pair.unavailable();
    }
    context.inventory_summary.set_text("设备：待同步");
    cancel_preview(&context.preview_cancel);
    context.streams.borrow_mut().stop();
}
fn set_notice(notice: &glib::WeakRef<Label>, text: &str) {
    if let Some(label) = notice.upgrade() {
        label.set_text(text);
        label.set_visible(!text.is_empty());
    }
}
struct PageProjection {
    flow: glib::WeakRef<FlowBox>,
    scroll: glib::WeakRef<gtk::ScrolledWindow>,
    notice: glib::WeakRef<Label>,
    cfg: ScrcpyForgeConfig,
    devices_cfg: Option<CardConfig>,
    scripts_cfg: Option<CardConfig>,
}
fn start_refresh_loop(
    projection: PageProjection,
    context: Rc<BuildContext>,
    rx: async_channel::Receiver<()>,
) {
    let PageProjection {
        flow,
        scroll,
        notice,
        cfg,
        devices_cfg,
        scripts_cfg,
    } = projection;
    glib::MainContext::default().spawn_local(async move{
        let mut backend_epoch=None;let mut failures=0_u32;let mut last_preview:Option<Instant>=None;let mut last_targets=HashSet::new();let mut previous_mode=None;
        let size=preview::Size::for_card((cfg.card_width-20).max(1),cfg.preview_height);
        'outer:loop{
            if context.token.is_cancelled(){break;}
            let epoch=context.backend.epoch.get();
            if backend_epoch!=Some(epoch){backend_epoch=Some(epoch);make_unavailable(&context);context.client.reset().await;last_preview=None;last_targets.clear();}
            let Some(mode)=active_mode(&flow,&context)else{
                context.events.borrow_mut().stop();context.streams.borrow_mut().stop();cancel_preview(&context.preview_cancel);release_textures(&context.views);last_preview=None;last_targets.clear();previous_mode=None;
                if !context.backend.available.get(){make_unavailable(&context);set_notice(&notice,"SF 服务不可用，设备状态待同步");}
                tokio::select!{_=context.token.cancelled()=>break,event=rx.recv()=>if event.is_err(){break;}}
                continue;
            };
            if previous_mode!=Some(mode){cancel_preview(&context.preview_cancel);last_preview=None;last_targets.clear();previous_mode=Some(mode);}
            let any_data=devices_cfg.is_some()||scripts_cfg.is_some()||context.inventory_summary.parent().is_some();
            if !any_data {context.events.borrow_mut().stop();tokio::select!{_=context.token.cancelled()=>break,event=rx.recv()=>if event.is_err(){break;}}continue;}
            context.events.borrow_mut().sync(true,&context.controls);
            let revision=context.client.revision();let client=context.client.clone();let mut task=context.handle.spawn(async move{client.snapshot().await});
            let result=loop {tokio::select!{
                _=context.token.cancelled()=>{task.abort();break 'outer;},
                result=&mut task=>break result,
                event=rx.recv()=>{
                    if event.is_err(){task.abort();break 'outer;}
                    let interrupted = active_mode(&flow,&context)!=Some(mode) || context.backend.epoch.get()!=epoch || context.client.revision()!=revision;
                    if interrupted {task.abort();continue 'outer;}
                },
            }};
            if active_mode(&flow,&context)!=Some(mode)||context.backend.epoch.get()!=epoch||context.client.revision()!=revision{continue;}
            match result{
                Ok(Ok(snapshot))=>{
                    failures=0;crate::core::error_limiter::recovered("scrcpy-forge:snapshot");context.controls.available.set(true);
                    set_notice(&notice,if snapshot.partial(){"部分服务数据暂不可用，相关操作已暂停"}else{""});
                    let summary=snapshot.excluded_transports.summary(snapshot.devices.len());
                    if context.inventory_summary.text().as_str()!=summary.as_str() { context.inventory_summary.set_text(&summary); }
                    let Some(flow_widget)=flow.upgrade()else{break;};let Some(scroll_widget)=scroll.upgrade()else{break;};
                    let changed=render_snapshot(&flow_widget,&context,&snapshot,devices_cfg.as_ref(),scripts_cfg.as_ref(),&cfg);
                    if changed{let wake_tx=context.wake.clone();glib::timeout_add_local_once(Duration::from_millis(60),move||wake(&wake_tx));}
                    let plan=preview_plan(&scroll_widget,&context,&snapshot,mode,size);
                    let interval=Duration::from_secs(cfg.preview_interval_seconds.saturating_mul(if mode==PreviewMode::Reduced{3}else{1}));
                    if plan.targets!=last_targets||last_preview.is_none_or(|last|last.elapsed()>=interval){
                        cancel_preview(&context.preview_cancel);last_targets=plan.targets;last_preview=Some(Instant::now());
                        if !plan.jobs.is_empty()||!plan.metric_devices.is_empty(){start_preview_round(context.clone(),scroll.clone(),plan.jobs,plan.metric_devices,size);}
                    }
                },
                error=>{failures=failures.saturating_add(1);make_unavailable(&context);last_preview=None;last_targets.clear();let message=match error{Ok(Err(e))=>e.to_string(),Err(e)=>e.to_string(),_=>String::new()};set_notice(&notice,&format!("SF 数据刷新失败：{message}"));crate::core::error_limiter::warn("scrcpy-forge:snapshot",format!("ScrcpyForge snapshot failed: {message}"));}
            }
            // Device/session metadata is cheap and cached. Preview frames are
            // independent: a slow phone cannot block healthy cards or controls.
            let delay=retry_delay(match mode{PreviewMode::Full=>cfg.preview_interval_seconds,PreviewMode::Reduced=>cfg.preview_interval_seconds.saturating_mul(3),_=>cfg.preview_interval_seconds.saturating_mul(8)},failures);
            tokio::select!{_=context.token.cancelled()=>break,_=glib::timeout_future(delay)=>{},event=rx.recv()=>if event.is_err(){break;}}
        }
        cancel_preview(&context.preview_cancel);context.streams.borrow_mut().stop();context.events.borrow_mut().stop();
    });
}

struct DevicePairWidgets {
    gate: Rc<controls::Gate>,
    preview: Option<(GtkBox, DevicePreviewWidgets)>,
    scripts: Option<(GtkBox, Rc<controls::Scripts>)>,
}
impl DevicePairWidgets {
    fn unavailable(&self) {
        if let Some((_, preview)) = &self.preview {
            preview.unavailable();
        }
        if let Some((_, scripts)) = &self.scripts {
            scripts.unavailable();
        }
    }
}
fn render_snapshot(
    flow: &FlowBox,
    context: &BuildContext,
    snapshot: &Snapshot,
    devices_cfg: Option<&CardConfig>,
    scripts_cfg: Option<&CardConfig>,
    cfg: &ScrcpyForgeConfig,
) -> bool {
    let keys = snapshot
        .devices
        .iter()
        .map(Device::key)
        .collect::<HashSet<_>>();
    let mut views = context.views.borrow_mut();
    let removed = views
        .keys()
        .filter(|k| !keys.contains(k.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    let mut changed = !removed.is_empty();
    for key in removed {
        if let Some(pair) = views.remove(&key) {
            if let Some((card, _)) = pair.preview {
                flow.remove(&card);
            }
            if let Some((card, _)) = pair.scripts {
                flow.remove(&card);
            }
        }
    }
    for device in &snapshot.devices {
        let pair = views.entry(device.key().to_owned()).or_insert_with(|| {
            changed = true;
            let gate = Rc::new(controls::Gate::default());
            let preview = devices_cfg.map(|card| {
                let preview = DevicePreviewWidgets::new(
                    device.key(),
                    &context.controls,
                    gate.clone(),
                    (cfg.card_width - 20).max(1),
                    cfg.preview_height,
                );
                let shell = shell(card, cfg);
                shell.body.append(&preview.root);
                flow.append(&shell.root);
                (shell.root, preview)
            });
            let scripts = scripts_cfg.map(|card| {
                let scripts = controls::Scripts::new(device.key(), &context.controls, gate.clone());
                let shell = shell(card, cfg);
                shell.body.append(&scripts.root);
                flow.append(&shell.root);
                (shell.root, scripts)
            });
            DevicePairWidgets {
                gate,
                preview,
                scripts,
            }
        });
        pair.gate.update_route(device, snapshot);
        if let Some((_, preview)) = &pair.preview {
            preview.update(
                device,
                snapshot.session(device),
                snapshot.has_session(device),
                snapshot.sessions_available,
            );
        }
        if let Some((_, scripts)) = &pair.scripts {
            scripts.update(device, snapshot);
        }
    }
    changed
}

struct PreviewJob {
    device: Device,
    session: Option<SessionState>,
    has_session: bool,
    generation: String,
    known_hash: Option<u64>,
}
struct PreviewPlan {
    targets: HashSet<String>,
    jobs: Vec<PreviewJob>,
    metric_devices: Vec<Device>,
}
fn visible(picture: &Picture, scroll: &gtk::ScrolledWindow) -> bool {
    if !picture.is_mapped() || scroll.width() <= 0 || scroll.height() <= 0 {
        return false;
    }
    picture.compute_bounds(scroll).is_some_and(|r| {
        r.width() > 0.0
            && r.height() > 0.0
            && r.x() < scroll.width() as f32
            && r.y() < scroll.height() as f32
            && r.x() + r.width() > 0.0
            && r.y() + r.height() > 0.0
    })
}
fn release_textures(views: &Views) {
    for pair in views.borrow().values() {
        if let Some((_, preview)) = &pair.preview {
            preview.clear_frame();
        }
    }
}
fn preview_plan(
    scroll: &gtk::ScrolledWindow,
    context: &BuildContext,
    snapshot: &Snapshot,
    mode: PreviewMode,
    size: preview::Size,
) -> PreviewPlan {
    let mut plan = PreviewPlan {
        targets: HashSet::new(),
        jobs: vec![],
        metric_devices: vec![],
    };
    let mut streams = vec![];
    let mut count = 0;
    let views = context.views.borrow();
    for device in &snapshot.devices {
        let Some((_, v)) = views.get(device.key()).and_then(|p| p.preview.as_ref()) else {
            continue;
        };
        let session = snapshot.session(device);
        let has_session = snapshot.has_session(device);
        let requested_mode = session
            .map(|s| s.preview_mode.as_str())
            .unwrap_or("five_seconds");
        let allowed = matches!(mode, PreviewMode::Full | PreviewMode::Reduced)
            && device.online()
            && snapshot.sessions_available
            && (!has_session || session.is_some())
            && requested_mode != "off"
            && visible(&v.picture, scroll)
            && count < preview::MAX_VISIBLE_PREVIEWS;
        if !allowed {
            v.clear_frame();
            if device.online() && requested_mode != "off" {
                v.frame_status.set_text("预览已暂停");
            }
            continue;
        }
        count += 1;
        let generation = v.generation.borrow().clone();
        plan.targets
            .insert(format!("{}|{generation}|{mode:?}", device.key()));
        if has_session {
            plan.metric_devices.push(device.clone());
        }
        if mode == PreviewMode::Full && has_session && requested_mode == "realtime" {
            streams.push(live::Target {
                key: device.key().into(),
                generation,
                picture: v.picture.clone(),
                status: v.frame_status.clone(),
                hash: v.frame_hash.clone(),
                size,
            });
        } else {
            plan.jobs.push(PreviewJob {
                device: device.clone(),
                session: session.cloned(),
                has_session,
                generation,
                known_hash: v.frame_hash.get(),
            });
        }
    }
    drop(views);
    context
        .streams
        .borrow_mut()
        .sync(streams, &context.client, &context.handle, &context.token);
    plan
}
enum PreviewUpdate {
    Frame {
        key: String,
        generation: String,
        result: anyhow::Result<(u64, Option<gtk::gdk::Texture>, Option<u64>)>,
    },
    Metrics(HashMap<String, SessionMetrics>),
}
fn start_preview_round(
    context: Rc<BuildContext>,
    scroll: glib::WeakRef<gtk::ScrolledWindow>,
    jobs: Vec<PreviewJob>,
    metric_devices: Vec<Device>,
    size: preview::Size,
) {
    let token = context.token.child_token();
    *context.preview_cancel.borrow_mut() = Some(token.clone());
    let (tx, rx) = async_channel::bounded(preview::MAX_VISIBLE_PREVIEWS + 1);
    let client = context.client.clone();
    let worker_token = token.clone();
    let metrics_tx = tx.clone();
    let metrics_token = token.clone();
    let metrics_client = client.clone();
    context.handle.spawn(async move{if !metric_devices.is_empty(){tokio::select!{_=metrics_token.cancelled()=>{},metrics=metrics_client.metrics(&metric_devices)=>{let _=metrics_tx.try_send(PreviewUpdate::Metrics(metrics));}}}});
    context.handle.spawn(async move{
        let mut pending=futures_util::stream::iter(jobs).map(|job|{let client=client.clone();let token=worker_token.clone();async move{
            let result=async {let frame=client.preview(&job.device,job.session.as_ref(),job.has_session).await?;
                if job.known_hash==Some(frame.hash){return Ok((frame.hash,None,frame.age_ms));}
                let texture=preview::decode(frame.bytes,size,token).await?;Ok((frame.hash,Some(texture),frame.age_ms))}.await;
            PreviewUpdate::Frame{key:job.device.key().into(),generation:job.generation,result}
        }}).buffer_unordered(4);
        // Overall deadline bounds work even when several devices are slow.
        let deadline=tokio::time::sleep(Duration::from_secs(8));tokio::pin!(deadline);
        loop {tokio::select!{_=worker_token.cancelled()=>break,_=&mut deadline=>break,result=pending.next()=>match result{Some(update)=>{let _=tx.try_send(update);},None=>break}}}
    });
    glib::MainContext::default().spawn_local(async move{
        loop{let update=tokio::select!{_=token.cancelled()=>break,result=rx.recv()=>match result{Ok(update)=>update,Err(_)=>break}};
            if token.is_cancelled()||!context.backend.available.get()||!matches!(current_mode(&context.runtime),PreviewMode::Full|PreviewMode::Reduced){break;}
            let Some(scroll)=scroll.upgrade()else{break;};let views=context.views.borrow();
            match update{
                PreviewUpdate::Frame{key,generation,result}=>{let Some((_,v))=views.get(&key).and_then(|pair|pair.preview.as_ref())else{continue;};if *v.generation.borrow()!=generation||!visible(&v.picture,&scroll){continue;}
                    match result{Ok((hash,texture,age))=>{if let Some(texture)=texture{v.picture.set_paintable(Some(&texture));}v.frame_hash.set(Some(hash));v.frame_status.set_text(if age.is_some_and(|age|age>10_000){"画面未更新（静止或暂未收到新帧）"}else{""});},Err(_)=>v.frame_status.set_text("预览暂不可用，等待重试")}
                },
                PreviewUpdate::Metrics(metrics)=>{for pair in views.values(){if let Some((_,v))=&pair.preview{let key=v.key.as_str();v.update_metrics(metrics.get(key));}}}
            }
        }
    });
}

struct DevicePreviewWidgets {
    root: GtkBox,
    picture: Picture,
    label: Label,
    details: Label,
    frame_status: Label,
    frame_hash: Rc<Cell<Option<u64>>>,
    generation: RefCell<String>,
    serial: RefCell<String>,
    key: String,
    mode: Rc<controls::Choice>,
    quality: Rc<controls::Choice>,
}
impl DevicePreviewWidgets {
    fn new(
        target: &str,
        context: &controls::Context,
        gate: Rc<controls::Gate>,
        width: i32,
        height: i32,
    ) -> Self {
        let root = GtkBox::new(Orientation::Vertical, 5);
        let picture = Picture::new();
        picture.set_can_shrink(true);
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.set_halign(Align::Fill);
        picture.set_hexpand(true);
        let viewport = gtk::ScrolledWindow::new();
        viewport.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Never);
        viewport.set_propagate_natural_width(false);
        viewport.set_propagate_natural_height(false);
        viewport.set_size_request(width, height.max(1));
        viewport.set_child(Some(&picture));
        root.append(&viewport);
        let label = Label::new(None);
        label.set_wrap(true);
        label.set_max_width_chars(20);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        root.append(&label);
        let details = Label::new(None);
        details.add_css_class("settings-desc");
        details.set_wrap(true);
        details.set_max_width_chars(24);
        details.set_visible(false);
        root.append(&details);
        let frame_status = Label::new(None);
        frame_status.set_wrap(true);
        frame_status.set_max_width_chars(24);
        frame_status.add_css_class("settings-desc");
        root.append(&frame_status);
        let status = Label::new(None);
        status.set_wrap(true);
        status.set_max_width_chars(24);
        let mode = controls::Choice::new(
            target,
            controls::Kind::PreviewMode,
            &status,
            context,
            gate.clone(),
        );
        let quality = controls::Choice::new(
            target,
            controls::Kind::PreviewProfile,
            &status,
            context,
            gate,
        );
        root.append(&mode.widget);
        root.append(&quality.widget);
        root.append(&status);
        Self {
            root,
            picture,
            label,
            details,
            frame_status,
            frame_hash: Rc::new(Cell::new(None)),
            generation: Default::default(),
            serial: Default::default(),
            key: target.into(),
            mode,
            quality,
        }
    }
    fn clear_frame(&self) {
        if self.frame_hash.replace(None).is_some() {
            self.picture.set_paintable(gtk::gdk::Paintable::NONE);
        }
    }
    fn unavailable(&self) {
        self.mode.unavailable();
        self.quality.unavailable();
        self.clear_frame();
        self.details.set_visible(false);
        self.frame_status.set_text("服务不可用，预览暂停");
    }
    fn update(
        &self,
        device: &Device,
        session: Option<&SessionState>,
        has_session: bool,
        sessions_available: bool,
    ) {
        let mode = session
            .map(|s| s.preview_mode.as_str())
            .unwrap_or("five_seconds");
        let generation = format!(
            "{}|{}|{mode}|{has_session}",
            device.serial,
            session.map(|s| s.session_id.as_str()).unwrap_or("")
        );
        if *self.generation.borrow() != generation {
            self.clear_frame();
            *self.generation.borrow_mut() = generation;
            self.details.set_visible(false);
        }
        *self.serial.borrow_mut() = device.serial.clone();
        let allowed = device.online() && has_session && sessions_available;
        self.mode
            .update(session.map(|s| s.preview_mode.as_str()), allowed);
        self.quality
            .update(session.map(|s| s.preview_profile.as_str()), allowed);
        if !device.online() || mode == "off" {
            self.clear_frame();
            self.frame_status.set_text(if mode == "off" {
                "预览已关闭"
            } else {
                "预览已暂停"
            });
        }
        let model = device.model.as_deref().unwrap_or(&device.serial);
        self.label.set_text(&format!(
            "{} · {}",
            compact_label(model, 24),
            device.state_label()
        ));
        let mut tooltip = device.serial.clone();
        if !device.aliases.is_empty() {
            tooltip.push_str(&format!("\n其他连接：{}", device.aliases.join("、")));
        }
        self.label
            .set_tooltip_text(Some(&compact_label(&tooltip, 320)));
    }
    fn update_metrics(&self, metrics: Option<&SessionMetrics>) {
        self.details.set_visible(metrics.is_some());
        if let Some(m) = metrics {
            self.details.set_text(&format!("解码 {:.1} · 预览 {:.1} · 脚本 {:.1} FPS · 帧龄 {:.0}ms\n延迟均值 {:.1} · P50 {:.1} / P95 {:.1} ms · 丢帧 {} · 重检 {}",m.decoded_fps,m.preview_fps,m.script_fps,m.latest_frame_age_ms,m.average_script_ms,m.script_p50_ms,m.script_p95_ms,m.dropped_script_frames,m.script_rescans));
        }
    }
}
fn compact_label(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

struct CardShell {
    root: GtkBox,
    body: GtkBox,
}

fn shell(config: &CardConfig, page: &ScrcpyForgeConfig) -> CardShell {
    let card = GtkBox::new(Orientation::Vertical, 5);
    card.add_css_class("card");
    card.add_css_class("pulsedeck-card");
    card.add_css_class("metric-card");
    card.add_css_class("scrcpy-forge-card");
    // A compact portrait card close to the classic 63:88 trading-card ratio.
    // Keeping the card itself narrow avoids placing a phone-shaped preview in
    // the middle of a stretched landscape panel with empty space on both sides.
    card.set_size_request(page.card_width.max(1), page.card_height.max(1));
    card.set_valign(Align::Start);
    card.set_halign(Align::Center);
    card.set_hexpand(false);
    card.set_vexpand(false);
    let title = Label::new(Some(&config.title));
    title.set_halign(Align::Center);
    title.add_css_class("metric-header-name");
    card.append(&title);
    if let Some(description) = &config.description {
        let label = Label::new(Some(description));
        label.set_wrap(true);
        label.add_css_class("settings-desc");
        card.append(&label);
    }
    let body = GtkBox::new(Orientation::Vertical, 5);
    let body_view = gtk::ScrolledWindow::new();
    body_view.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    body_view.set_propagate_natural_width(false);
    body_view.set_propagate_natural_height(false);
    body_view.set_min_content_height(0);
    body_view.set_vexpand(true);
    body_view.set_child(Some(&body));
    card.append(&body_view);
    CardShell { root: card, body }
}

fn default_cards() -> Vec<CardConfig> {
    vec![
        card("backend", "外部服务", 10),
        card("devices", "设备预览", 20),
        card("scripts", "设备脚本", 30),
    ]
}
fn card(role: &str, title: &str, order: i32) -> CardConfig {
    CardConfig {
        role: role.into(),
        title: title.into(),
        order,
        enabled: true,
        icon: None,
        description: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_levels_map_to_plugin_preview_modes() {
        assert_eq!(preview_mode(WorkLevel::Full, false), PreviewMode::Full);
        assert_eq!(
            preview_mode(WorkLevel::Reduced, false),
            PreviewMode::Reduced
        );
        assert_eq!(
            preview_mode(WorkLevel::Minimal, false),
            PreviewMode::MetadataOnly
        );
        assert_eq!(
            preview_mode(WorkLevel::Suspended, false),
            PreviewMode::Stopped
        );
        assert_eq!(preview_mode(WorkLevel::Full, true), PreviewMode::Stopped);
    }
}
