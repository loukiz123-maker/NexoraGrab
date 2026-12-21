//! Индикатор в системном трее KDE (org.kde.StatusNotifierItem).
//!
//! Реализовано напрямую поверх сессионной шины D-Bus (GIO): объект
//! регистрируется в watcher'е, клик по иконке показывает окно
//! программы, подсказка отражает состояние очереди загрузок.
//! Если сессии D-Bus нет или watcher недоступен (например, при
//! запуске под Xvfb в CI), иконка молча не создаётся — работа
//! программы от этого не зависит.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk4::gio;
use gtk4::glib::variant::ToVariant;
use gtk4::prelude::*;
use gtk4::ApplicationWindow;

const TRAY_PATH: &str = "/StatusNotifierItem";
const TRAY_INTERFACE: &str = "org.kde.StatusNotifierItem";
const WATCHER_BUS: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";

const TRAY_XML: &str = r##"
<node>
  <interface name="org.kde.StatusNotifierItem">
    <property name="Category" type="s" access="read"/>
    <property name="Id" type="s" access="read"/>
    <property name="Title" type="s" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="IconName" type="s" access="read"/>
    <property name="AttentionIconName" type="s" access="read"/>
    <property name="ToolTip" type="(ssia(iiay))" access="read"/>
    <method name="Activate">
      <arg type="i" direction="in"/>
      <arg type="i" direction="in"/>
    </method>
    <method name="SecondaryActivate">
      <arg type="i" direction="in"/>
      <arg type="i" direction="in"/>
    </method>
    <method name="ContextMenu">
      <arg type="i" direction="in"/>
      <arg type="i" direction="in"/>
    </method>
  </interface>
</node>
"##;

struct TrayState {
    tooltip_body: String,
}

pub struct TrayItem {
    conn: gio::DBusConnection,
    _registration_id: gio::RegistrationId,
    state: Rc<RefCell<TrayState>>,
}

fn tooltip_variant(body: &str) -> gtk4::glib::Variant {
    let tip: (String, String, Vec<(i32, i32, Vec<u8>)>, String) = (
        "NexoraGrab".to_string(),
        "nexoragrab".to_string(),
        Vec::new(),
        body.to_string(),
    );
    tip.to_variant()
}

/// Создаёт иконку в трее. Возвращает None, если нет сессии D-Bus,
/// нет watcher'а или регистрация не удалась (программа работает без трея).
pub fn init(window: &ApplicationWindow) -> Option<TrayItem> {
    let conn = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>).ok()?;
    let node = gio::DBusNodeInfo::for_xml(TRAY_XML).ok()?;
    let iface = node.interfaces().first()?;
    let state = Rc::new(RefCell::new(TrayState {
        tooltip_body: "Очередь пуста".to_string(),
    }));
    let window_c = window.clone();
    let state_c = state.clone();
    let registration_id = conn
        .register_object(TRAY_PATH, iface)
        .method_call(move |_conn, _sender, _path, _iface, method, _params, invocation| {
            match method {
                "Activate" | "SecondaryActivate" | "ContextMenu" => {
                    window_c.present();
                }
                _ => {}
            }
            invocation.return_value(None);
        })
        .property(move |_conn, _sender, _path, _iface, prop| match prop {
            "Category" => "ApplicationStatus".to_string().to_variant(),
            "Id" => "nexoragrab".to_string().to_variant(),
            "Title" => "NexoraGrab".to_string().to_variant(),
            "Status" => "Active".to_string().to_variant(),
            "IconName" | "AttentionIconName" => "nexoragrab".to_string().to_variant(),
            "ToolTip" => tooltip_variant(&state_c.borrow().tooltip_body),
            _ => String::new().to_variant(),
        })
        .build()
        .ok()?;

    let unique = conn.unique_name()?;
    let service = format!("{unique}{TRAY_PATH}");
    let params = (service,).to_variant();
    let registered = conn.call_sync(
        Some(WATCHER_BUS),
        WATCHER_PATH,
        WATCHER_BUS,
        "RegisterStatusNotifierItem",
        Some(&params),
        None,
        gio::DBusCallFlags::NONE,
        3000,
        None::<&gio::Cancellable>,
    );
    if registered.is_err() {
        let _ = conn.unregister_object(registration_id);
        return None;
    }
    Some(TrayItem {
        conn,
        _registration_id: registration_id,
        state,
    })
}

impl TrayItem {
    /// Обновляет текст подсказки; при изменении шлёт PropertiesChanged.
    pub fn set_tooltip_body(&self, text: &str) {
        {
            let mut st = self.state.borrow_mut();
            if st.tooltip_body == text {
                return;
            }
            st.tooltip_body = text.to_string();
        }
        let body = self.state.borrow().tooltip_body.clone();
        let mut changed: HashMap<String, gtk4::glib::Variant> = HashMap::new();
        changed.insert("ToolTip".to_string(), tooltip_variant(&body));
        let params = (TRAY_INTERFACE.to_string(), changed, Vec::<String>::new()).to_variant();
        let _ = self.conn.emit_signal(
            None,
            TRAY_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            Some(&params),
        );
    }
}
