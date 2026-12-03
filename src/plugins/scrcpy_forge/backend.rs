//! Application-owned daemon lifecycle. Rebuilding a GTK page never stops a
//! running backend or resets the user's explicit start/stop intent.
use super::{
    config::PageConfig,
    service::{Client, DaemonController, HealthInfo},
};
use gtk::prelude::*;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Intent {
    Discover,
    On,
    Off,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Starting,
    Stopping,
}

pub(super) struct Backend {
    daemon: DaemonController,
    intent: Cell<Intent>,
    phase: Cell<Phase>,
    pub available: Rc<Cell<bool>>,
    pub epoch: Cell<u64>,
    status: RefCell<String>,
    web_url: RefCell<Option<String>>,
    starting_until: Cell<Option<Instant>>,
    subscribers: RefCell<Vec<async_channel::Sender<()>>>,
}
thread_local! { static BACKENDS:RefCell<HashMap<String,Rc<Backend>>> = RefCell::new(HashMap::new()); }
impl Backend {
    fn new() -> Self {
        Self {
            daemon: DaemonController::default(),
            intent: Cell::new(Intent::Discover),
            phase: Cell::new(Phase::Idle),
            available: Rc::new(Cell::new(false)),
            epoch: Cell::new(0),
            status: RefCell::new("检查中…".into()),
            web_url: Default::default(),
            starting_until: Cell::new(None),
            subscribers: Default::default(),
        }
    }
    pub fn for_config(config: &PageConfig) -> Rc<Self> {
        let key = config
            .parsed_url()
            .map(|url| url.as_str().trim_end_matches('/').to_owned())
            .unwrap_or_else(|_| config.api_url.clone());
        BACKENDS.with(|map| {
            map.borrow_mut()
                .entry(key)
                .or_insert_with(|| Rc::new(Self::new()))
                .clone()
        })
    }
    pub fn subscribe(&self) -> async_channel::Receiver<()> {
        let (tx, rx) = async_channel::bounded(1);
        let mut subscribers = self.subscribers.borrow_mut();
        subscribers.retain(|sender| !sender.is_closed());
        subscribers.push(tx);
        rx
    }
    fn notify(&self) {
        self.subscribers.borrow_mut().retain(|tx| {
            let _ = tx.try_send(());
            !tx.is_closed()
        });
    }
    fn bump(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }
    fn set_available(&self, value: bool) {
        if !value {
            self.set_web_url(None);
        }
        if self.available.replace(value) != value {
            self.bump();
            self.notify();
        }
    }
    fn set_status(&self, text: impl Into<String>) {
        let text = text.into();
        if *self.status.borrow() != text {
            *self.status.borrow_mut() = text;
            self.notify();
        }
    }
    pub fn should_probe(&self) -> bool {
        self.intent.get() != Intent::Off && self.phase.get() == Phase::Idle
    }
    fn toggle_active(&self) -> bool {
        self.intent.get() == Intent::On || self.available.get()
    }
    fn set_web_url(&self, url: Option<String>) {
        if *self.web_url.borrow() != url {
            *self.web_url.borrow_mut() = url;
            self.notify();
        }
    }
    pub fn apply_probe(&self, epoch: u64, health: Option<HealthInfo>) {
        if self.epoch.get() != epoch || !self.should_probe() {
            return;
        }
        if let Some(health) = health {
            self.set_web_url(health.web_url);
            self.intent.set(Intent::On);
            self.starting_until.set(None);
            self.set_available(true);
            self.set_status("运行中");
        } else {
            self.set_web_url(None);
            self.set_available(false);
            let starting = self
                .starting_until
                .get()
                .is_some_and(|deadline| Instant::now() < deadline)
                && self.daemon.running();
            if starting {
                self.set_status("正在启动…");
            } else if self.intent.get() == Intent::On {
                let _ = self.daemon.running();
                self.starting_until.set(None);
                self.set_status("连接中断，正在重试…");
            } else {
                self.set_status("未运行");
            }
        }
    }
    pub fn start(
        self: &Rc<Self>,
        config: PageConfig,
        client: Client,
        handle: &tokio::runtime::Handle,
        app_token: CancellationToken,
    ) {
        if !config.is_local() || self.phase.get() != Phase::Idle {
            return;
        }
        self.intent.set(Intent::On);
        self.phase.set(Phase::Starting);
        self.bump();
        self.set_status("正在启动…");
        self.notify();
        let epoch = self.epoch.get();
        let backend = self.clone();
        let completion_token = app_token.clone();
        let probe = handle.spawn(async move {
            tokio::select! {_=app_token.cancelled()=>None,result=client.health_info()=>Some(result)}
        });
        glib::MainContext::default().spawn_local(async move {
            let result = probe.await;
            if backend.epoch.get() != epoch || completion_token.is_cancelled() {
                return;
            }
            backend.phase.set(Phase::Idle);
            match result {
                Ok(Some(Some(health))) => {
                    backend.set_web_url(health.web_url);
                    backend.set_available(true);
                    backend.starting_until.set(None);
                    backend.set_status("运行中");
                }
                Ok(Some(None)) => {
                    let started =
                        config
                            .auth_token()
                            .map_err(std::io::Error::other)
                            .and_then(|token| {
                                backend.daemon.start(
                                    &config.daemon_program,
                                    &config.daemon_args,
                                    token.as_deref(),
                                )
                            });
                    match started {
                        Ok(()) => {
                            backend
                                .starting_until
                                .set(Some(Instant::now() + Duration::from_secs(25)));
                            backend.set_status("正在启动…");
                        }
                        Err(error) => {
                            backend.intent.set(Intent::Discover);
                            backend.set_status(format!("启动失败：{error}"));
                        }
                    }
                }
                _ => {
                    backend.intent.set(Intent::Discover);
                    backend.set_status("启动已取消");
                }
            }
            backend.notify();
        });
    }
    pub fn stop(self: &Rc<Self>, client: Client, handle: &tokio::runtime::Handle) {
        if self.phase.get() != Phase::Idle {
            return;
        }
        self.intent.set(Intent::Off);
        self.phase.set(Phase::Stopping);
        self.starting_until.set(None);
        self.bump();
        self.set_available(false);
        self.set_status("正在停止…");
        self.notify();
        let epoch = self.epoch.get();
        let backend = self.clone();
        let child = self.daemon.take();
        let task = handle.spawn(async move {
            let accepted = client.shutdown().await.is_ok();
            let owned = child.is_some();
            if let Some(child) = child {
                let _ =
                    tokio::task::spawn_blocking(move || super::service::stop_child_blocking(child))
                        .await;
            }
            // A successful API response or an owned child shutdown must be
            // followed by an unreachable endpoint. A failed probe alone is
            // not proof an unowned service stopped.
            let mut reachable = false;
            for _ in 0..3 {
                reachable = client.healthy().await;
                if !reachable {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            (!reachable && (accepted || owned), reachable)
        });
        glib::MainContext::default().spawn_local(async move {
            let (stopped, reachable) = task.await.unwrap_or((false, false));
            if backend.epoch.get() != epoch {
                return;
            }
            backend.phase.set(Phase::Idle);
            if stopped {
                backend.set_status("已停止");
            } else {
                backend.intent.set(Intent::On);
                backend.set_available(reachable);
                backend.set_status("停止未确认，请重试");
            }
            backend.notify();
        });
    }
}
pub(super) fn shutdown_owned() {
    BACKENDS.with(|map| {
        for (_, backend) in map.borrow_mut().drain() {
            backend.daemon.stop();
        }
    });
}

pub(super) struct Widgets {
    pub status: gtk::Label,
    pub web: gtk::Label,
    pub toggle: gtk::Switch,
    pub connect: gtk::Button,
    updating: Rc<Cell<bool>>,
}
impl Widgets {
    pub fn new(
        config: &PageConfig,
        backend: &Rc<Backend>,
        client: Client,
        handle: tokio::runtime::Handle,
        application: CancellationToken,
    ) -> Self {
        let status = gtk::Label::new(Some("检查中…"));
        status.set_halign(gtk::Align::Start);
        status.set_hexpand(true);
        status.set_wrap(true);
        status.update_property(&[gtk::accessible::Property::Label("ScrcpyForge 服务状态")]);
        let web = gtk::Label::new(Some("Web：待连接"));
        web.set_halign(gtk::Align::Start);
        web.set_wrap(true);
        web.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        web.set_max_width_chars(28);
        web.set_selectable(true);
        web.add_css_class("dim-label");
        let toggle = gtk::Switch::new();
        toggle.update_property(&[gtk::accessible::Property::Label(
            "启用或停止 ScrcpyForge 服务",
        )]);
        let local = config.is_local();
        toggle.set_tooltip_text(Some(if local {
            "启动或停止 ScrcpyForge 外部服务"
        } else {
            "远程服务由其主机管理"
        }));
        let connect = gtk::Button::with_label("连接无线设备");
        connect.set_hexpand(true);
        connect.set_sensitive(false);
        let updating = Rc::new(Cell::new(false));
        toggle.connect_active_notify({
            let updating = updating.clone();
            let backend = backend.clone();
            let config = config.clone();
            move |toggle| {
                if updating.get() || !local || backend.phase.get() != Phase::Idle {
                    return;
                }
                if toggle.is_active() {
                    backend.start(config.clone(), client.clone(), &handle, application.clone());
                } else {
                    backend.stop(client.clone(), &handle);
                }
            }
        });
        let result = Self {
            status,
            web,
            toggle,
            connect,
            updating,
        };
        result.sync(backend, local);
        result
    }
    pub fn sync(&self, backend: &Backend, local: bool) {
        self.updating.set(true);
        self.toggle.set_active(backend.toggle_active());
        self.toggle
            .set_sensitive(local && backend.phase.get() == Phase::Idle);
        self.updating.set(false);
        self.status.set_text(&backend.status.borrow());
        let web_url = backend.web_url.borrow();
        self.web.set_text(
            &web_url
                .as_deref()
                .map(|url| format!("Web：{url}"))
                .unwrap_or_else(|| "Web：待连接".into()),
        );
        self.web.set_tooltip_text(web_url.as_deref());
        self.connect
            .set_sensitive(backend.available.get() && backend.phase.get() == Phase::Idle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transient_health_failure_keeps_intent_and_reprobes() {
        let backend = Backend::new();
        backend.apply_probe(
            0,
            Some(HealthInfo {
                web_url: Some("http://workstation.local:27180/".into()),
            }),
        );
        let epoch = backend.epoch.get();
        backend.apply_probe(epoch, None);
        assert!(!backend.available.get());
        assert!(backend.toggle_active());
        assert!(backend.should_probe());
        backend.apply_probe(
            backend.epoch.get(),
            Some(HealthInfo {
                web_url: Some("http://workstation.local:27180/".into()),
            }),
        );
        assert!(backend.available.get());
    }
    #[test]
    fn old_probe_cannot_reverse_stop() {
        let backend = Backend::new();
        let epoch = backend.epoch.get();
        backend.intent.set(Intent::Off);
        backend.phase.set(Phase::Stopping);
        backend.bump();
        backend.apply_probe(
            epoch,
            Some(HealthInfo {
                web_url: Some("http://workstation.local:27180/".into()),
            }),
        );
        assert!(!backend.available.get());
        assert!(!backend.toggle_active());
    }
    #[test]
    fn rebuilding_page_reuses_application_owned_backend() {
        let config = PageConfig::default();
        let first = Backend::for_config(&config);
        let second = Backend::for_config(&config);
        assert!(Rc::ptr_eq(&first, &second));
    }
}
