//! Wireless ADB discovery and pairing, hosted in a modal dialog.

use std::{cell::Cell, rc::Rc, time::Duration};

use gtk::prelude::*;
use gtk::{Box as GtkBox, Button, DropDown, Entry, Label, Orientation, PasswordEntry};
use tokio_util::sync::CancellationToken;

use super::service::{wireless_endpoint_valid, Client, PairingService};
use crate::core::runtime::RuntimeHandle;

enum Event {
    Discovered(String, Result<Vec<PairingService>, String>),
    Paired(Result<bool, String>),
    Connected(Result<(), String>),
}

struct Ui {
    search: Button,
    select: DropDown,
    endpoint: Entry,
    code: PasswordEntry,
    pair: Button,
    connect: Button,
    status: Label,
    busy: Cell<bool>,
}

impl Ui {
    fn busy(&self, busy: bool) {
        self.busy.set(busy);
        self.search.set_sensitive(!busy);
        self.select.set_sensitive(!busy);
        self.pair.set_sensitive(!busy);
        self.connect.set_sensitive(!busy);
    }
}

pub(super) fn attach(
    button: &Button,
    client: Client,
    handle: tokio::runtime::Handle,
    runtime: RuntimeHandle,
    cancellation: CancellationToken,
    service_event: async_channel::Sender<()>,
    available: Rc<Cell<bool>>,
) {
    let current = glib::WeakRef::<gtk::Window>::new();
    button.connect_clicked(move |button| {
        if !available.get() || cancellation.is_cancelled() { return; }
        if let Some(dialog) = current.upgrade() {
            dialog.present();
            return;
        }
        let Some(parent) = button.root().and_downcast::<gtk::Window>() else {
            return;
        };
        let dialog = gtk::Window::builder()
            .title("连接无线设备")
            .transient_for(&parent)
            .modal(true)
            .destroy_with_parent(true)
            .default_width(480)
            .resizable(false)
            .build();
        current.set(Some(&dialog));
        dialog.set_titlebar(Some(&gtk::HeaderBar::new()));
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed({
            let dialog = dialog.downgrade();
            move |_, key, _, _| {
                if key == gtk::gdk::Key::Escape {
                    if let Some(dialog) = dialog.upgrade() { dialog.destroy(); }
                    glib::Propagation::Stop
                } else { glib::Propagation::Proceed }
            }
        });
        dialog.add_controller(keys);
        dialog.connect_close_request(|dialog| {
            dialog.destroy();
            glib::Propagation::Stop
        });

        let body = GtkBox::new(Orientation::Vertical, 12);
        for set_margin in [
            GtkBox::set_margin_top,
            GtkBox::set_margin_bottom,
            GtkBox::set_margin_start,
            GtkBox::set_margin_end,
        ] {
            set_margin(&body, 20);
        }
        dialog.set_child(Some(&body));
        let instructions = Label::new(Some(
            "手机与电脑需在同一网络。\n在手机打开「开发者选项 → 无线调试 → 使用配对码配对设备」，并保持该页面打开。",
        ));
        instructions.set_wrap(true);
        instructions.set_max_width_chars(48);
        instructions.set_xalign(0.0);
        body.append(&instructions);

        let search = Button::with_label("重新搜索");
        let select = DropDown::from_strings(&["手动输入配对地址"]);
        select.set_hexpand(true);
        select.update_property(&[gtk::accessible::Property::Label("发现的配对设备")]);
        let search_row = GtkBox::new(Orientation::Horizontal, 8);
        search_row.append(&select);
        search_row.append(&search);
        body.append(&search_row);
        let endpoint = Entry::builder()
            .placeholder_text("配对地址，例如 192.168.1.10:37123")
            .max_length(512)
            .build();
        endpoint.update_property(&[gtk::accessible::Property::Label("配对地址和端口")]);
        body.append(&endpoint);
        let code = PasswordEntry::builder().show_peek_icon(true).build();
        code.update_property(&[gtk::accessible::Property::Label("六位配对码")]);
        body.append(&Label::new(Some("手机显示的六位配对码")));
        body.append(&code);
        let pair = Button::with_label("配对并连接");
        pair.add_css_class("suggested-action");
        body.append(&pair);
        let status = Label::new(None);
        status.set_wrap(true);
        status.set_max_width_chars(48);
        status.set_xalign(0.0);
        status.set_selectable(true);
        body.append(&status);

        // Retain the previous direct-connect workflow for devices already paired.
        let fallback = gtk::Expander::builder().label("已配对设备：手动连接").build();
        let fallback_body = GtkBox::new(Orientation::Vertical, 8);
        let hint = Label::new(Some("填写无线调试首页的连接地址；连接端口与配对端口不同。"));
        hint.set_wrap(true);
        hint.set_max_width_chars(48);
        hint.set_xalign(0.0);
        fallback_body.append(&hint);
        let connection_endpoint = Entry::builder()
            .placeholder_text("连接地址:端口")
            .max_length(512)
            .build();
        connection_endpoint.update_property(&[gtk::accessible::Property::Label("已配对设备的连接地址")]);
        fallback_body.append(&connection_endpoint);
        let connect = Button::with_label("连接已配对设备");
        fallback_body.append(&connect);
        fallback.set_child(Some(&fallback_body));
        body.append(&fallback);
        let close = Button::with_label("关闭");
        close.set_halign(gtk::Align::End);
        close.connect_clicked({
            let dialog = dialog.downgrade();
            move |_| { if let Some(dialog) = dialog.upgrade() { dialog.destroy(); } }
        });
        body.append(&close);

        let ui = Rc::new(Ui { search, select, endpoint, code, pair, connect, status, busy: Cell::new(false) });
        let (tx, rx) = async_channel::bounded::<Event>(4);
        let token = cancellation.child_token();
        let lease = Rc::new(std::cell::RefCell::new(None));
        dialog.connect_destroy({
            let token = token.clone();
            let tx = tx.clone();
            let code = ui.code.clone();
            let lease = lease.clone();
            move |_| {
                code.set_text("");
                token.cancel();
                tx.close();
                lease.borrow_mut().take();
            }
        });
        ui.select.connect_selected_notify({
            let endpoint = ui.endpoint.clone();
            move |select| {
                if select.selected() == 0 { return; }
                if let Some(item) = select.selected_item().and_downcast::<gtk::StringObject>() {
                    // The list stores endpoint first, then a human-readable name.
                    if let Some(address) = item.string().split(" · ").next() {
                        endpoint.set_text(address);
                    }
                }
            }
        });
        ui.search.connect_clicked({
            let ui = Rc::downgrade(&ui);
            let client = client.clone();
            let handle = handle.clone();
            let tx = tx.clone();
            let token = token.clone();
            let runtime = runtime.clone();
            let lease = lease.clone();
            let available = available.clone();
            move |_| {
                let Some(ui) = ui.upgrade() else { return; };
                if ui.busy.get() { return; }
                if !available.get() || token.is_cancelled() { ui.status.set_text("SF 服务不可用，请恢复后重试。"); return; }
                ui.busy(true);
                ui.status.set_text("正在搜索配对设备…");
                lease.replace(Some(runtime.begin_interaction(Duration::from_secs(25))));
                let original = ui.endpoint.text().to_string();
                let client = client.clone();
                let tx = tx.clone();
                let token = token.clone();
                handle.spawn(async move {
                    tokio::select! {
                        _ = token.cancelled() => {},
                        result = client.pairing_services() => {
                            let _ = tx.try_send(Event::Discovered(original, result.map_err(|e| e.to_string())));
                        }
                    }
                });
            }
        });
        ui.pair.connect_clicked({
            let ui = Rc::downgrade(&ui);
            let client = client.clone();
            let handle = handle.clone();
            let tx = tx.clone();
            let token = token.clone();
            let runtime = runtime.clone();
            let lease = lease.clone();
            let available = available.clone();
            move |_| {
                let Some(ui) = ui.upgrade() else { return; };
                if ui.busy.get() { return; }
                if !available.get() || token.is_cancelled() { ui.status.set_text("SF 服务不可用，请恢复后重试。"); return; }
                let endpoint = ui.endpoint.text().trim().to_string();
                let code = ui.code.text().to_string();
                if !wireless_endpoint_valid(&endpoint) {
                    ui.status.set_text("请填写手机配对页面显示的地址和端口，如 192.168.1.10:37123。");
                    ui.endpoint.grab_focus();
                    return;
                }
                if code.len() != 6 || !code.bytes().all(|c| c.is_ascii_digit()) {
                    ui.status.set_text("请输入手机显示的六位数字配对码。");
                    ui.code.grab_focus();
                    return;
                }
                ui.code.set_text("");
                ui.busy(true);
                ui.status.set_text("正在配对并连接…");
                lease.replace(Some(runtime.begin_interaction(Duration::from_secs(65))));
                let client = client.clone();
                let tx = tx.clone();
                let token = token.clone();
                handle.spawn(async move {
                    tokio::select! {
                        _ = token.cancelled() => {},
                        result = client.pair(&endpoint, &code) => {
                            let _ = tx.try_send(Event::Paired(result.map_err(|e| e.to_string())));
                        }
                    }
                });
            }
        });
        ui.connect.connect_clicked({
            let ui = Rc::downgrade(&ui);
            let client = client.clone();
            let handle = handle.clone();
            let tx = tx.clone();
            let token = token.clone();
            let runtime = runtime.clone();
            let lease = lease.clone();
            let available = available.clone();
            move |_| {
                let Some(ui) = ui.upgrade() else { return; };
                if ui.busy.get() { return; }
                if !available.get() || token.is_cancelled() { ui.status.set_text("SF 服务不可用，请恢复后重试。"); return; }
                let endpoint = connection_endpoint.text().trim().to_string();
                if !wireless_endpoint_valid(&endpoint) {
                    ui.status.set_text("请输入无线调试首页显示的连接地址和端口。");
                    connection_endpoint.grab_focus();
                    return;
                }
                ui.busy(true);
                ui.status.set_text("正在连接已配对设备…");
                lease.replace(Some(runtime.begin_interaction(Duration::from_secs(35))));
                let client = client.clone();
                let tx = tx.clone();
                let token = token.clone();
                handle.spawn(async move {
                    tokio::select! {
                        _ = token.cancelled() => {},
                        result = client.connect(&endpoint) => {
                            let _ = tx.try_send(Event::Connected(result.map_err(|e| e.to_string())));
                        }
                    }
                });
            }
        });
        let weak_dialog = dialog.downgrade();
        let service_event = service_event.clone();
        let receiver_ui = ui.clone();
        glib::MainContext::default().spawn_local(async move {
            loop {
                let event = tokio::select! {
                    _ = token.cancelled() => { if let Some(dialog) = weak_dialog.upgrade() { dialog.destroy(); } break; },
                    event = rx.recv() => match event { Ok(event) => event, Err(_) => break },
                };
                let Some(_dialog) = weak_dialog.upgrade() else { break; };
                let ui = &receiver_ui;
                ui.busy(false);
                lease.borrow_mut().take();
                match event {
                    Event::Discovered(original, Ok(services)) => {
                        let mut items = vec!["手动输入配对地址".to_owned()];
                        items.extend(services.iter().map(|s| format!("{} · {}", s.endpoint, s.name)));
                        let values: Vec<&str> = items.iter().map(String::as_str).collect();
                        // Preserve anything typed while discovery was running.
                        let entered = ui.endpoint.text().to_string();
                        let unchanged = entered == original;
                        ui.select.set_model(Some(&gtk::StringList::new(&values)));
                        ui.select.set_selected(0);
                        if unchanged && original.is_empty() && !services.is_empty() {
                            ui.select.set_selected(1);
                        } else if !unchanged || !original.is_empty() {
                            ui.endpoint.set_text(&entered);
                        }
                        ui.status.set_text(if services.is_empty() {
                            "未发现配对设备。请保持手机配对页面打开后重新搜索，或手动输入配对地址。"
                        } else { "请选择设备或手动填写配对地址，然后输入六位配对码。" });
                    }
                    Event::Discovered(_, Err(error)) => ui.status.set_text(&format!("搜索失败：{error}。请确认后端已开启，也可手动输入地址。")),
                    Event::Paired(Ok(connected)) => {
                        let _ = service_event.try_send(());
                        ui.status.set_text(if connected { "配对并连接成功，可以关闭此窗口。" } else {
                            fallback.set_expanded(true);
                            "配对成功，但尚未自动连接。请在下方输入无线调试首页的连接地址。"
                        });
                    }
                    Event::Connected(Ok(())) => {
                        let _ = service_event.try_send(());
                        ui.status.set_text("连接成功，可以关闭此窗口。");
                    }
                    Event::Paired(Err(error)) | Event::Connected(Err(error)) => {
                        ui.status.set_text(&format!("连接失败：{error}。请检查地址和配对码，重新输入后重试。"));
                    }
                }
            }
        });
        dialog.present();
        ui.search.emit_clicked();
    });
}
