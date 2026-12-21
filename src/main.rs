//! NexoraGrab — графический интерфейс для загрузки видео и аудио
//! через yt-dlp. Скачивание выполняется только по явному нажатию
//! пользователем кнопки «Скачать», в фоновых потоках; окно не зависает.
//!
//! Программа помогает скачивать материалы при наличии у пользователя
//! права на загрузку и при соблюдении условий соответствующего сервиса.
//! DRM и защита доступа ею не обходятся.

mod json;
mod tray;
mod yt;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use gtk4::gio::prelude::{ApplicationCommandLineExt, ApplicationExt, ApplicationExtManual, FileExt};
use gtk4::glib::prelude::ObjectExt;
use gtk4::prelude::*;
use gtk4::{gio, glib, Application, ApplicationWindow};

const APP_ID: &str = "io.github.loukiz123maker.NexoraGrab";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

// ---------------------------------------------------------------------------
// Состояние приложения (живёт в UI-потоке)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum TaskStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

struct Task {
    id: u64,
    title: String,
    url_display: String,
    kind_label: String,
    status: TaskStatus,
    progress: f64, // -1.0 — размер неизвестен
    speed: String,
    eta: String,
    file: Option<PathBuf>,
    dir: PathBuf,
    message: String,
    spec: yt::DownloadSpec,
}

struct RowWidgets {
    status_label: gtk4::Label,
    bar: gtk4::ProgressBar,
    open_btn: gtk4::Button,
    resume_btn: gtk4::Button,
    folder_btn: gtk4::Button,
    cancel_btn: gtk4::Button,
    remove_btn: gtk4::Button,
}

struct State {
    tasks: Vec<Task>,
    rows: HashMap<u64, RowWidgets>,
    next_id: u64,
    download_dir: PathBuf,
    concurrency: usize,
    probe: Option<yt::ProbeInfo>,
    options: Vec<yt::FormatOption>,
    playlist: Option<yt::PlaylistInfo>,
    playlist_options: Vec<yt::FormatOption>,
    playlist_checks: Vec<gtk4::CheckButton>,
    initial_url: Option<String>,
    updating: bool,
    checking_update: bool,
    probing: bool,
    deps_known: bool,
    ytdlp: Option<String>,
    ytdlp_version: Option<String>,
    ffmpeg: Option<String>,
    children: HashMap<u64, Arc<Mutex<Option<Child>>>>,
    cancels: HashMap<u64, Arc<AtomicBool>>,
    history: Vec<yt::HistoryRecord>,
    update_ready: Option<yt::ReleaseInfo>,
    installing_update: bool,
    tray: Option<tray::TrayItem>,
}

type SharedState = Rc<RefCell<State>>;

struct Ui {
    app: Application,
    url_entry: gtk4::Entry,
    check_btn: gtk4::Button,
    download_btn: gtk4::Button,
    folder_btn: gtk4::Button,
    folder_label: gtk4::Label,
    title_label: gtk4::Label,
    meta_label: gtk4::Label,
    format_dropdown: gtk4::DropDown,
    format_row: gtk4::Box,
    playlist_panel: gtk4::Box,
    playlist_list: gtk4::ListBox,
    playlist_dropdown: gtk4::DropDown,
    playlist_download_btn: gtk4::Button,
    playlist_from_spin: gtk4::SpinButton,
    playlist_to_spin: gtk4::SpinButton,
    status_label: gtk4::Label,
    deps_label: gtk4::Label,
    deps_hint: gtk4::Label,
    update_btn: gtk4::Button,
    app_update_btn: gtk4::Button,
    history_btn: gtk4::Button,
    history_panel: gtk4::Box,
    history_list: gtk4::Box,
    history_clear_btn: gtk4::Button,
    tasks_box: gtk4::ListBox,
    concurrency_spin: gtk4::SpinButton,
    tx: mpsc::Sender<Msg>,
}

enum Msg {
    DepsDone {
        /// (путь к программе, версия)
        ytdlp: Option<(String, String)>,
        ffmpeg: Option<String>,
    },
    ProbeDone {
        result: Result<yt::ProbeOutcome, String>,
    },
    YtdlpUpdateDone {
        result: Result<String, String>,
    },
    AppUpdateChecked {
        result: Result<yt::ReleaseInfo, String>,
    },
    AppUpdateInstalled {
        result: Result<String, String>,
    },
    Progress {
        id: u64,
        fraction: f64,
        speed: String,
        eta: String,
    },
    TaskFinished {
        id: u64,
        outcome: yt::DlOutcome,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum StatusKind {
    Info,
    Error,
    Ok,
    Warn,
}

// ---------------------------------------------------------------------------
// Настройки (только папка и число одновременных загрузок; без ссылок)
// ---------------------------------------------------------------------------

fn settings_path() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(
        Path::new(&home)
            .join(".config")
            .join("nexoragrab")
            .join("settings.conf"),
    )
}

fn history_path() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(
        Path::new(&home)
            .join(".config")
            .join("nexoragrab")
            .join("history.tsv"),
    )
}

fn cache_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return Some(Path::new(&xdg).join("nexoragrab"));
        }
    }
    let home = std::env::var("HOME").ok()?;
    Some(Path::new(&home).join(".cache").join("nexoragrab"))
}

fn default_download_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let downloads = Path::new(&home).join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
        return Path::new(&home).to_path_buf();
    }
    PathBuf::from(".")
}

fn load_settings() -> (PathBuf, usize) {
    let mut dir = default_download_dir();
    let mut concurrency = 2usize;
    if let Some(path) = settings_path() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                if let Some(value) = line.strip_prefix("dir=") {
                    if !value.trim().is_empty() {
                        dir = PathBuf::from(value.trim());
                    }
                } else if let Some(value) = line.strip_prefix("concurrency=") {
                    if let Ok(n) = value.trim().parse::<usize>() {
                        concurrency = n.clamp(1, 3);
                    }
                }
            }
        }
    }
    (dir, concurrency)
}

fn save_settings(dir: &Path, concurrency: usize) {
    let Some(path) = settings_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let text = format!(
        "dir={}\nconcurrency={}\n",
        dir.to_string_lossy(),
        concurrency
    );
    let _ = std::fs::write(path, text);
}

// ---------------------------------------------------------------------------
// Вспомогательные функции интерфейса
// ---------------------------------------------------------------------------

fn set_status(ui: &Ui, text: &str, kind: StatusKind) {
    let label = &ui.status_label;
    for class in ["nx-error", "nx-success", "nx-warn"] {
        label.remove_css_class(class);
    }
    match kind {
        StatusKind::Error => label.add_css_class("nx-error"),
        StatusKind::Ok => label.add_css_class("nx-success"),
        StatusKind::Warn => label.add_css_class("nx-warn"),
        StatusKind::Info => {}
    }
    label.set_text(text);
}

fn format_history_time(ts: i64) -> String {
    glib::DateTime::from_unix_local(ts)
        .and_then(|dt| dt.format("%d.%m.%Y %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn rebuild_history_rows(ui: &Ui, records: &[yt::HistoryRecord]) {
    while let Some(child) = ui.history_list.first_child() {
        ui.history_list.remove(&child);
    }
    if records.is_empty() {
        let label = gtk4::Label::builder()
            .label("История пуста — завершённые загрузки появятся здесь.")
            .xalign(0.0)
            .build();
        label.add_css_class("nx-dim");
        ui.history_list.append(&label);
        return;
    }
    for rec in records.iter().rev().take(50) {
        let (mark, class) = match rec.state.as_str() {
            "done" => ("✓", "nx-success"),
            "failed" => ("✗", "nx-error"),
            "cancelled" => ("↩", "nx-warn"),
            _ => ("·", ""),
        };
        let text = format!(
            "{}  {}  {} — {}",
            format_history_time(rec.ts),
            mark,
            rec.title,
            rec.path
        );
        let label = gtk4::Label::builder().xalign(0.0).build();
        label.set_text(&text);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        if !class.is_empty() {
            label.add_css_class(class);
        }
        label.set_tooltip_text(Some(&format!("{}\n{}", rec.url, rec.path)));
        ui.history_list.append(&label);
    }
}

/// Обновляет подсказку трея по числу активных и стоящих в очереди задач.
fn refresh_tray(state: &State) {
    let Some(tray) = &state.tray else { return };
    let running = state
        .tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Running)
        .count();
    let queued = state
        .tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Queued)
        .count();
    let text = if running > 0 {
        format!("Активных загрузок: {running}")
    } else if queued > 0 {
        format!("В очереди: {queued}")
    } else {
        "Очередь пуста".to_string()
    };
    tray.set_tooltip_body(&text);
}

fn refresh_controls(state: &State, ui: &Ui) {
    let deps_ready = state.deps_known && state.ytdlp.is_some();
    ui.check_btn.set_sensitive(deps_ready && !state.probing);
    let has_option = state
        .probe
        .is_some()
        .then(|| {
            (ui.format_dropdown.selected() as usize) < state.options.len() && !state.options.is_empty()
        })
        .unwrap_or(false);
    ui.download_btn
        .set_sensitive(deps_ready && !state.probing && has_option);
    let playlist_ready = state.playlist.is_some()
        && !state.playlist_options.is_empty()
        && (ui.playlist_dropdown.selected() as usize) < state.playlist_options.len();
    ui.playlist_download_btn
        .set_sensitive(deps_ready && !state.probing && playlist_ready);
    ui.update_btn.set_sensitive(deps_ready && !state.updating);
    ui.app_update_btn
        .set_sensitive(!state.checking_update && !state.installing_update);
}

/// Текст строки зависимостей и подсказки (по версии yt-dlp и наличию FFmpeg).
fn deps_texts(
    ytdlp_version: Option<&str>,
    has_ytdlp: bool,
    ffmpeg_version: Option<&str>,
) -> (String, String) {
    let mut deps_text = String::new();
    let mut hint = String::new();
    if has_ytdlp {
        match ytdlp_version {
            Some(v) => deps_text.push_str(&format!("yt-dlp {v} установлен")),
            None => deps_text.push_str("yt-dlp установлен"),
        }
    } else {
        deps_text.push_str("yt-dlp НЕ найден");
        hint.push_str(
            "Для работы нужен yt-dlp: sudo pacman -S yt-dlp (пакет есть в репозиториях CachyOS). ",
        );
    }
    deps_text.push_str(" · ");
    match ffmpeg_version {
        Some(v) => deps_text.push_str(&format!("FFmpeg {v} установлен")),
        None => {
            deps_text.push_str("FFmpeg НЕ найден");
            hint.push_str(
                "Для объединения видео+звука и конвертации в MP3 нужен FFmpeg: sudo pacman -S ffmpeg.",
            );
        }
    }
    (deps_text, hint)
}

fn apply_deps_labels(ui: &Ui, has_ytdlp: bool, has_ffmpeg: bool, text: &str, hint: &str) {
    ui.deps_label.set_text(text);
    ui.deps_label.remove_css_class("nx-error");
    ui.deps_label.remove_css_class("nx-warn");
    ui.deps_label.remove_css_class("nx-success");
    ui.deps_label.add_css_class("nx-dim");
    if !has_ytdlp {
        ui.deps_label.add_css_class("nx-error");
    } else if !has_ffmpeg {
        ui.deps_label.add_css_class("nx-warn");
    } else {
        ui.deps_label.add_css_class("nx-success");
    }
    ui.deps_hint.set_text(hint.trim());
    ui.deps_hint.set_visible(!hint.trim().is_empty());
}

fn open_with_xdg(path: &Path) {
    let _ = std::process::Command::new("xdg-open")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn task_status_text(task: &Task) -> String {
    match task.status {
        TaskStatus::Queued => format!("В очереди · {} · {}", task.kind_label, task.url_display),
        TaskStatus::Running => {
            let mut parts = vec![task.kind_label.clone()];
            if task.progress >= 0.0 {
                parts.push(format!("{}%", (task.progress * 100.0).round() as i64));
            }
            if !task.speed.is_empty() {
                parts.push(task.speed.clone());
            }
            if !task.eta.is_empty() {
                parts.push(format!("осталось ~{}", task.eta));
            }
            format!("Загрузка · {}", parts.join(" · "))
        }
        TaskStatus::Done => "Готово".to_string(),
        TaskStatus::Failed => {
            if task.message.is_empty() {
                "Ошибка загрузки".to_string()
            } else {
                format!("Ошибка: {}", task.message)
            }
        }
        TaskStatus::Cancelled => {
            if task.message.is_empty() {
                "Отменено".to_string()
            } else {
                task.message.clone()
            }
        }
    }
}

fn sync_row(state: &State, _ui: &Ui, id: u64) {
    let Some(task) = state.tasks.iter().find(|t| t.id == id) else {
        return;
    };
    let Some(row) = state.rows.get(&id) else { return };
    row.status_label.set_text(&task_status_text(task));
    if task.progress >= 0.0 {
        row.bar.set_fraction(task.progress.clamp(0.0, 1.0));
        row.bar.set_text(Some(&format!(
            "{}%",
            (task.progress * 100.0).round() as i64
        )));
    } else if task.status == TaskStatus::Running {
        row.bar.set_fraction(0.0);
        row.bar.set_text(Some("…"));
    } else if task.status == TaskStatus::Done {
        row.bar.set_fraction(1.0);
        row.bar.set_text(Some("100%"));
    }
    let finished = matches!(
        task.status,
        TaskStatus::Done | TaskStatus::Failed | TaskStatus::Cancelled
    );
    row.open_btn.set_sensitive(task.file.is_some());
    row.open_btn.set_visible(task.status == TaskStatus::Done);
    row.resume_btn.set_visible(matches!(
        task.status,
        TaskStatus::Failed | TaskStatus::Cancelled
    ));
    row.folder_btn.set_visible(task.file.is_some() || finished);
    row.cancel_btn
        .set_visible(matches!(task.status, TaskStatus::Queued | TaskStatus::Running));
    row.remove_btn.set_visible(finished);
}

/// Запускает очередные загрузки, пока есть свободные «слоты».
fn scheduler(state: &SharedState, ui: &Rc<Ui>) {
    let mut st = state.borrow_mut();
    let mut running = st
        .tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Running)
        .count();
    while running < st.concurrency {
        let Some(index) = st
            .tasks
            .iter()
            .position(|t| t.status == TaskStatus::Queued)
        else {
            break;
        };
        let id = st.tasks[index].id;
        let spec = st.tasks[index].spec.clone();
        st.tasks[index].status = TaskStatus::Running;

        let slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        st.children.insert(id, slot.clone());
        st.cancels.insert(id, cancel_flag.clone());

        let (ev_tx, ev_rx) = mpsc::channel::<yt::DlEvent>();
        let msg_tx = ui.tx.clone();
        let slot_for_worker = slot.clone();
        std::thread::spawn(move || {
            let outcome = yt::run_download(&spec, cancel_flag, ev_tx, slot_for_worker);
            let _ = msg_tx.send(Msg::TaskFinished { id, outcome });
        });
        let msg_tx2 = ui.tx.clone();
        std::thread::spawn(move || {
            for event in ev_rx {
                let yt::DlEvent::Progress {
                    fraction,
                    speed,
                    eta,
                } = event;
                let _ = msg_tx2.send(Msg::Progress {
                    id,
                    fraction,
                    speed,
                    eta,
                });
            }
        });

        running += 1;
        sync_row(&st, ui, id);
    }
}

fn cancel_task(state: &SharedState, ui: &Rc<Ui>, id: u64) {
    let mut cancelled_from_queue = false;
    {
        let mut st = state.borrow_mut();
        let status = st
            .tasks
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.status.clone());
        match status {
            Some(TaskStatus::Queued) => {
                if let Some(task) = st.tasks.iter_mut().find(|t| t.id == id) {
                    task.status = TaskStatus::Cancelled;
                    task.message =
                        "Снята из очереди до начала загрузки. Файл не создавался.".to_string();
                }
                cancelled_from_queue = true;
                sync_row(&st, ui, id);
            }
            Some(TaskStatus::Running) => {
                if let Some(flag) = st.cancels.get(&id) {
                    flag.store(true, Ordering::SeqCst);
                }
                if let Some(slot) = st.children.get(&id) {
                    if let Some(child) = slot.lock().unwrap().as_mut() {
                        let _ = child.kill();
                    }
                }
                if let Some(task) = st.tasks.iter_mut().find(|t| t.id == id) {
                    task.speed.clear();
                    task.eta.clear();
                }
                sync_row(&st, ui, id);
            }
            _ => {}
        }
    }
    if cancelled_from_queue {
        scheduler(state, ui);
    }
}

fn remove_task(state: &SharedState, ui: &Rc<Ui>, id: u64) {
    {
        let mut st = state.borrow_mut();
        st.tasks.retain(|t| t.id != id);
        st.rows.remove(&id);
        st.children.remove(&id);
        st.cancels.remove(&id);
    }
    rebuild_rows(state, ui);
}

/// Полностью перестраивает строки очереди (при добавлении/удалении задач).
fn rebuild_rows(state: &SharedState, ui: &Rc<Ui>) {
    let mut st = state.borrow_mut();
    while let Some(child) = ui.tasks_box.first_child() {
        ui.tasks_box.remove(&child);
    }
    st.rows.clear();

    let ids: Vec<u64> = st.tasks.iter().map(|t| t.id).collect();
    for id in ids {
        let Some(task) = st.tasks.iter().find(|t| t.id == id) else {
            continue;
        };
        let title = task.title.clone();

        let title_label = gtk4::Label::builder()
            .label(&title)
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .hexpand(true)
            .build();
        let status_label = gtk4::Label::builder().xalign(0.0).wrap(true).build();
        status_label.add_css_class("nx-dim");

        let text_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(4)
            .hexpand(true)
            .build();
        text_box.append(&title_label);
        text_box.append(&status_label);

        let bar = gtk4::ProgressBar::builder()
            .show_text(true)
            .hexpand(true)
            .build();

        let main_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(4)
            .hexpand(true)
            .build();
        main_box.append(&text_box);
        main_box.append(&bar);

        let open_btn = gtk4::Button::with_label("Открыть файл");
        let resume_btn = gtk4::Button::with_label("Продолжить");
        let folder_btn = gtk4::Button::with_label("Папка");
        let cancel_btn = gtk4::Button::with_label("Отменить");
        let remove_btn = gtk4::Button::with_label("Убрать");
        for b in [&open_btn, &resume_btn, &folder_btn, &cancel_btn, &remove_btn] {
            b.set_margin_start(4);
            b.set_margin_end(4);
        }

        // Обработчики кнопок строки. Состояние ищется по id в момент нажатия,
        // поэтому актуально даже после завершения загрузки.
        {
            let state_c = state.clone();
            open_btn.connect_clicked(move |_| {
                let file = state_c
                    .borrow()
                    .tasks
                    .iter()
                    .find(|t| t.id == id)
                    .and_then(|t| t.file.clone());
                if let Some(path) = file {
                    open_with_xdg(&path);
                }
            });
        }
        {
            // «Продолжить»: ставит ту же загрузку заново в конец очереди;
            // если остался .part, yt-dlp продолжит его докачивать.
            let state_c = state.clone();
            let ui_c = ui.clone();
            resume_btn.connect_clicked(move |_| {
                let spec_data = state_c
                    .borrow()
                    .tasks
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| {
                        (
                            t.title.clone(),
                            t.spec.url.clone(),
                            t.kind_label.clone(),
                            t.spec.selector.clone(),
                            t.spec.extract_mp3,
                        )
                    });
                let Some((title, url, kind_label, selector, extract_mp3)) = spec_data else {
                    return;
                };
                let option = yt::FormatOption {
                    label: kind_label,
                    selector,
                    extract_mp3,
                };
                match add_task(&state_c, &title, &url, &option) {
                    Ok(()) => {
                        rebuild_rows(&state_c, &ui_c);
                        scheduler(&state_c, &ui_c);
                        set_status(
                            &ui_c,
                            &format!("«{title}» добавлено в очередь для продолжения."),
                            StatusKind::Ok,
                        );
                    }
                    Err(message) => set_status(&ui_c, &message, StatusKind::Error),
                }
            });
        }
        {
            let state_c = state.clone();
            folder_btn.connect_clicked(move |_| {
                let dir = state_c
                    .borrow()
                    .tasks
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| match &t.file {
                        Some(f) => f
                            .parent()
                            .map(|p| p.to_path_buf())
                            .unwrap_or_else(|| t.dir.clone()),
                        None => t.dir.clone(),
                    });
                if let Some(path) = dir {
                    open_with_xdg(&path);
                }
            });
        }
        {
            let state_c = state.clone();
            let ui_c = ui.clone();
            cancel_btn.connect_clicked(move |_| {
                cancel_task(&state_c, &ui_c, id);
            });
        }
        {
            let state_c = state.clone();
            let ui_c = ui.clone();
            remove_btn.connect_clicked(move |_| {
                remove_task(&state_c, &ui_c, id);
            });
        }

        let buttons_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .build();
        buttons_box.append(&open_btn);
        buttons_box.append(&resume_btn);
        buttons_box.append(&folder_btn);
        buttons_box.append(&cancel_btn);
        buttons_box.append(&remove_btn);

        let row_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(10)
            .margin_end(10)
            .build();
        row_box.append(&main_box);
        row_box.append(&buttons_box);

        let list_row = gtk4::ListBoxRow::builder().child(&row_box).build();
        ui.tasks_box.append(&list_row);

        st.rows.insert(
            id,
            RowWidgets {
                status_label,
                bar,
                open_btn,
                resume_btn,
                folder_btn,
                cancel_btn,
                remove_btn,
            },
        );
        sync_row(&st, ui, id);
    }
}

fn set_playlist_dropdown(ui: &Ui, options: &[yt::FormatOption]) {
    if options.is_empty() {
        let list = gtk4::StringList::new(&["Нет доступных вариантов"]);
        ui.playlist_dropdown.set_model(Some(&list));
    } else {
        let labels: Vec<String> = options.iter().map(|o| o.label.clone()).collect();
        let refs: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
        let list = gtk4::StringList::new(&refs);
        ui.playlist_dropdown.set_model(Some(&list));
    }
    ui.playlist_dropdown.set_selected(0);
}

/// Отмечает диапазон записей плейлиста (1-based, включительно;
/// граница за пределами списка обрезается, порядок не важен).
fn apply_range(flags: &mut [bool], from_1based: usize, to_1based: usize) {
    if flags.is_empty() {
        return;
    }
    let mut a = from_1based.clamp(1, flags.len());
    let mut b = to_1based.clamp(1, flags.len());
    if a > b {
        std::mem::swap(&mut a, &mut b);
    }
    for flag in flags.iter_mut().take(b).skip(a - 1) {
        *flag = true;
    }
}

fn rebuild_playlist_rows(state: &SharedState, ui: &Rc<Ui>) {
    let mut st = state.borrow_mut();
    while let Some(child) = ui.playlist_list.first_child() {
        ui.playlist_list.remove(&child);
    }
    st.playlist_checks.clear();
    let Some(playlist) = st.playlist.clone() else {
        return;
    };
    for entry in &playlist.entries {
        let dur = entry.duration.map(yt::format_duration).unwrap_or_default();
        let label = if dur.is_empty() {
            entry.title.clone()
        } else {
            format!("{} · {dur}", entry.title)
        };
        let check = gtk4::CheckButton::builder().label(&label).active(true).build();
        let row = gtk4::ListBoxRow::builder().child(&check).build();
        ui.playlist_list.append(&row);
        st.playlist_checks.push(check);
    }

    let upper = (st.playlist_checks.len() as f64).max(1.0);
    ui.playlist_from_spin.adjustment().set_upper(upper);
    ui.playlist_to_spin.adjustment().set_upper(upper);
    ui.playlist_from_spin.set_value(1.0);
    ui.playlist_to_spin.set_value(upper);
}

/// Добавляет одну задачу в очередь (общий путь для одиночного видео и плейлиста).
fn add_task(
    state: &SharedState,
    title: &str,
    url: &str,
    option: &yt::FormatOption,
) -> Result<(), String> {
    let (dir, ytdlp_path) = {
        let st = state.borrow();
        (
            st.download_dir.clone(),
            st.ytdlp.clone().unwrap_or_else(|| "yt-dlp".to_string()),
        )
    };
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Не удалось создать папку загрузки {}: {e}", dir.display()))?;
    let stem = yt::unique_stem(&dir, title);
    let spec = yt::DownloadSpec {
        ytdlp: ytdlp_path,
        url: url.to_string(),
        dir: dir.clone(),
        stem,
        selector: option.selector.clone(),
        extract_mp3: option.extract_mp3,
    };
    let mut st = state.borrow_mut();
    let id = st.next_id;
    st.next_id += 1;
    st.tasks.push(Task {
        id,
        title: title.to_string(),
        url_display: yt::redact_url(url),
        kind_label: option.label.clone(),
        status: TaskStatus::Queued,
        progress: -1.0,
        speed: String::new(),
        eta: String::new(),
        file: None,
        dir,
        message: String::new(),
        spec,
    });
    Ok(())
}

fn enqueue_playlist_download(state: &SharedState, ui: &Rc<Ui>) {
    let (entries, actives, option) = {
        let st = state.borrow();
        let Some(playlist) = &st.playlist else {
            set_status(ui, "Плейлист не загружен.", StatusKind::Error);
            return;
        };
        let index = ui.playlist_dropdown.selected() as usize;
        let Some(option) = st.playlist_options.get(index).cloned() else {
            set_status(ui, "Выберите формат для плейлиста.", StatusKind::Error);
            return;
        };
        let actives: Vec<bool> = st.playlist_checks.iter().map(|c| c.is_active()).collect();
        (playlist.entries.clone(), actives, option)
    };

    let mut added = 0usize;
    let mut first_error: Option<String> = None;
    for (entry, active) in entries.iter().zip(actives.iter()) {
        if !active {
            continue;
        }
        match add_task(state, &entry.title, &entry.url, &option) {
            Ok(()) => added += 1,
            Err(message) => {
                if first_error.is_none() {
                    first_error = Some(message);
                }
            }
        }
    }
    if added > 0 {
        rebuild_rows(state, ui);
        scheduler(state, ui);
        set_status(
            ui,
            &format!("В очередь добавлено записей: {added}."),
            StatusKind::Ok,
        );
    } else if let Some(message) = first_error {
        set_status(ui, &message, StatusKind::Error);
    } else {
        set_status(
            ui,
            "Не выбрано ни одной записи плейлиста.",
            StatusKind::Error,
        );
    }
}

fn fill_options(state: &mut State, ui: &Ui, info: &yt::ProbeInfo, options: Vec<yt::FormatOption>) {
    ui.title_label.set_text(&info.title);
    ui.title_label.set_visible(true);
    state.options = options;
    if state.options.is_empty() {
        let list = gtk4::StringList::new(&["Доступные форматы не найдены"]);
        ui.format_dropdown.set_model(Some(&list));
        ui.format_dropdown.set_selected(0);
        set_status(
            ui,
            "yt-dlp получил информацию, но доступных форматов не нашлось.",
            StatusKind::Error,
        );
    } else {
        let labels: Vec<String> = state.options.iter().map(|o| o.label.clone()).collect();
        let refs: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
        let list = gtk4::StringList::new(&refs);
        ui.format_dropdown.set_model(Some(&list));
        ui.format_dropdown.set_selected(0);
    }
    state.probe = Some(info.clone());
}

fn handle_msg(state: &SharedState, ui: &Rc<Ui>, msg: Msg) {
    match msg {
        Msg::DepsDone { ytdlp, ffmpeg } => {
            let (probe_snapshot, has_playlist) = {
                let mut st = state.borrow_mut();
                st.deps_known = true;
                st.ytdlp = ytdlp.as_ref().map(|(p, _)| p.clone());
                st.ytdlp_version = ytdlp.as_ref().map(|(_, v)| v.clone());
                st.ffmpeg = ffmpeg.clone();
                (st.probe.clone(), st.playlist.is_some())
            };

            let (deps_text, hint) = deps_texts(
                ytdlp.as_ref().map(|(_, v)| v.as_str()),
                ytdlp.is_some(),
                ffmpeg.as_deref(),
            );
            apply_deps_labels(ui, ytdlp.is_some(), ffmpeg.is_some(), &deps_text, &hint);

            if let Some(probe_info) = probe_snapshot {
                let options = yt::build_options(&probe_info.formats, ffmpeg.is_some());
                let mut st = state.borrow_mut();
                fill_options(&mut st, ui, &probe_info, options);
            }
            if has_playlist {
                let options = yt::build_playlist_options(ffmpeg.is_some());
                set_playlist_dropdown(ui, &options);
                let mut st = state.borrow_mut();
                st.playlist_options = options;
            }
            refresh_controls(&state.borrow(), ui);

            // Ссылка, переданная при запуске (CLI / «открыть с помощью»):
            // автоматически проверяем её, когда yt-dlp найден.
            let pending = {
                let mut st = state.borrow_mut();
                st.initial_url.take()
            };
            if pending.is_some() && state.borrow().ytdlp.is_some() {
                start_probe(state, ui);
            }
        }
        Msg::YtdlpUpdateDone { result } => {
            {
                let mut st = state.borrow_mut();
                st.updating = false;
                if let Ok(version) = &result {
                    st.ytdlp_version = Some(version.clone());
                }
            }
            match result {
                Ok(version) => {
                    let (text, hint) = {
                        let st = state.borrow();
                        deps_texts(
                            Some(&version),
                            st.ytdlp.is_some(),
                            st.ffmpeg.as_deref(),
                        )
                    };
                    let has_ffmpeg = state.borrow().ffmpeg.is_some();
                    apply_deps_labels(ui, true, has_ffmpeg, &text, &hint);
                    set_status(
                        ui,
                        &format!("yt-dlp обновлён до версии {version}."),
                        StatusKind::Ok,
                    );
                }
                Err(message) => {
                    set_status(ui, &message, StatusKind::Error);
                }
            }
            refresh_controls(&state.borrow(), ui);
        }
        Msg::AppUpdateChecked { result } => {
            {
                let mut st = state.borrow_mut();
                st.checking_update = false;
            }
            match result {
                Ok(info) if yt::version_is_newer(&info.tag, CURRENT_VERSION) => {
                    let tag = info.tag.clone();
                    {
                        let mut st = state.borrow_mut();
                        st.update_ready = Some(info);
                    }
                    ui.app_update_btn
                        .set_label(&format!("Установить NexoraGrab {tag}"));
                    set_status(
                        ui,
                        &format!(
                            "Доступна NexoraGrab {tag} (установлена {CURRENT_VERSION}). Нажмите кнопку «Установить…» ещё раз: файл скачается, контрольная сумма SHA-256 сверится, и только потом программа заменится."
                        ),
                        StatusKind::Warn,
                    );
                }
                Ok(_) => {
                    set_status(
                        ui,
                        &format!("Установлена актуальная версия NexoraGrab {CURRENT_VERSION}."),
                        StatusKind::Ok,
                    );
                }
                Err(message) => {
                    set_status(ui, &message, StatusKind::Error);
                }
            }
            refresh_controls(&state.borrow(), ui);
        }
        Msg::AppUpdateInstalled { result } => {
            {
                let mut st = state.borrow_mut();
                st.installing_update = false;
            }
            match result {
                Ok(tag) => {
                    {
                        let mut st = state.borrow_mut();
                        st.update_ready = None;
                    }
                    ui.app_update_btn.set_label("Обновления NexoraGrab");
                    set_status(
                        ui,
                        &format!(
                            "NexoraGrab {tag} установлено. Перезапустите программу, чтобы использовать новую версию."
                        ),
                        StatusKind::Ok,
                    );
                    let notification = gio::Notification::new("NexoraGrab обновлён");
                    notification.set_body(Some(&format!(
                        "Установлена версия {tag}. Перезапустите программу."
                    )));
                    ui.app.send_notification(Some("update-done"), &notification);
                }
                Err(message) => {
                    set_status(ui, &message, StatusKind::Error);
                }
            }
            refresh_controls(&state.borrow(), ui);
        }
        Msg::ProbeDone { result } => {
            match result {
                Ok(yt::ProbeOutcome::Single(info)) => {
                    let has_ffmpeg = state.borrow().ffmpeg.is_some();
                    let options = yt::build_options(&info.formats, has_ffmpeg);
                    {
                        let mut st = state.borrow_mut();
                        st.probing = false;
                        st.playlist = None;
                        st.playlist_options.clear();
                        st.playlist_checks.clear();
                        fill_options(&mut st, ui, &info, options);
                    }
                    ui.playlist_panel.set_visible(false);
                    ui.format_row.set_visible(true);
                    ui.download_btn.set_visible(true);
                    let meta_parts: Vec<String> = vec![
                        info.uploader.clone().unwrap_or_default(),
                        info.duration.map(yt::format_duration).unwrap_or_default(),
                    ]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect();
                    ui.meta_label.set_text(&meta_parts.join(" · "));
                    ui.meta_label.set_visible(!meta_parts.is_empty());
                    set_status(
                        ui,
                        "Ссылка проверена. Выберите формат и нажмите «Скачать».",
                        StatusKind::Ok,
                    );
                }
                Ok(yt::ProbeOutcome::Playlist(info)) => {
                    let has_ffmpeg = state.borrow().ffmpeg.is_some();
                    let options = yt::build_playlist_options(has_ffmpeg);
                    {
                        let mut st = state.borrow_mut();
                        st.probing = false;
                        st.probe = None;
                        st.options.clear();
                        st.playlist_options = options.clone();
                        st.playlist = Some(info.clone());
                    }
                    set_playlist_dropdown(ui, &options);
                    rebuild_playlist_rows(state, ui);
                    let title = info
                        .title
                        .clone()
                        .unwrap_or_else(|| "Плейлист".to_string());
                    ui.title_label.set_text(&title);
                    ui.title_label.set_visible(true);
                    ui.meta_label
                        .set_text(&format!("Плейлист · {} записей", info.entries.len()));
                    ui.meta_label.set_visible(true);
                    ui.playlist_panel.set_visible(true);
                    ui.format_row.set_visible(false);
                    ui.download_btn.set_visible(false);
                    set_status(
                        ui,
                        "Это плейлист. Отметьте нужные записи, выберите формат и нажмите «Скачать выбранные».",
                        StatusKind::Ok,
                    );
                }
                Err(message) => {
                    {
                        let mut st = state.borrow_mut();
                        st.probing = false;
                        st.probe = None;
                        st.options.clear();
                        st.playlist = None;
                        st.playlist_options.clear();
                        st.playlist_checks.clear();
                    }
                    ui.playlist_panel.set_visible(false);
                    ui.format_row.set_visible(true);
                    ui.download_btn.set_visible(true);
                    set_status(ui, &message, StatusKind::Error);
                }
            }
            refresh_controls(&state.borrow(), ui);
        }
        Msg::Progress {
            id,
            fraction,
            speed,
            eta,
        } => {
            {
                let mut st = state.borrow_mut();
                if let Some(task) = st.tasks.iter_mut().find(|t| t.id == id) {
                    if fraction >= 0.0 {
                        task.progress = fraction;
                    }
                    task.speed = speed;
                    task.eta = eta;
                }
                sync_row(&st, ui, id);
            }
        }
        Msg::TaskFinished { id, outcome } => {
            let mut history_rec: Option<yt::HistoryRecord> = None;
            let was_running = {
                let mut st = state.borrow_mut();
                let was_running = st
                    .tasks
                    .iter()
                    .any(|t| t.id == id && t.status == TaskStatus::Running);
                if let Some(task) = st.tasks.iter_mut().find(|t| t.id == id) {
                    task.speed.clear();
                    task.eta.clear();
                    if outcome.cancelled {
                        task.status = TaskStatus::Cancelled;
                        task.message = outcome.note.clone();
                        if task.progress < 0.0 {
                            task.progress = 0.0;
                        }
                    } else if let Some(file) = outcome.file.clone() {
                        task.status = TaskStatus::Done;
                        task.file = Some(file);
                        task.progress = 1.0;
                        task.message.clear();
                        // Уведомление о завершении (нужен установленный .desktop;
                        // при запуске из дерева сборки может молча не показываться).
                        let title_short: String = task.title.chars().take(80).collect();
                        let notification =
                            gio::Notification::new("NexoraGrab — загрузка завершена");
                        notification.set_body(Some(&title_short));
                        ui.app.send_notification(Some("download-done"), &notification);
                    } else {
                        task.status = TaskStatus::Failed;
                        task.message = outcome.error.clone().unwrap_or_default();
                        if !outcome.note.is_empty() {
                            if task.message.is_empty() {
                                task.message = outcome.note.clone();
                            } else {
                                task.message = format!("{}\n{}", task.message, outcome.note);
                            }
                        }
                    }
                }
                if let Some(task) = st.tasks.iter().find(|t| t.id == id) {
                    let state_name = match task.status {
                        TaskStatus::Done => "done",
                        TaskStatus::Failed => "failed",
                        TaskStatus::Cancelled => "cancelled",
                        _ => "",
                    };
                    if !state_name.is_empty() {
                        let path_text = if task.status == TaskStatus::Done {
                            task.file
                                .as_ref()
                                .map(|p| p.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        } else {
                            task.dir.to_string_lossy().into_owned()
                        };
                        history_rec = Some(yt::HistoryRecord {
                            ts: yt::now_unix(),
                            state: state_name.to_string(),
                            title: task.title.clone(),
                            url: yt::redact_url(&task.spec.url),
                            path: path_text,
                        });
                    }
                }
                st.children.remove(&id);
                st.cancels.remove(&id);
                sync_row(&st, ui, id);
                was_running
            };
            if was_running {
                scheduler(state, ui);
            }
            if let Some(rec) = history_rec {
                {
                    let mut st = state.borrow_mut();
                    st.history.push(rec.clone());
                    if st.history.len() > yt::MAX_HISTORY_RECORDS {
                        let excess = st.history.len() - yt::MAX_HISTORY_RECORDS;
                        st.history.drain(..excess);
                    }
                }
                if let Some(path) = history_path() {
                    std::thread::spawn(move || {
                        let _ = yt::append_history(&path, &rec);
                    });
                }
                if ui.history_panel.is_visible() {
                    let st = state.borrow();
                    rebuild_history_rows(ui, &st.history);
                }
            }
        }
    }
    refresh_tray(&state.borrow());
}

// ---------------------------------------------------------------------------
// Построение интерфейса
// ---------------------------------------------------------------------------

fn load_css() {
    let provider = gtk4::CssProvider::new();
    provider.load_from_string(
        "
        window, dialog { background-color: #1e1f24; color: #ececec; }
        .nx-title { font-size: 20px; font-weight: bold; color: #f5f5f5; }
        .nx-dim { color: #9aa0a6; font-size: 12px; }
        .nx-error { color: #ff7a7a; }
        .nx-success { color: #7bd88a; }
        .nx-warn { color: #ffc857; }
        button { border-radius: 6px; padding: 6px 12px; }
        entry, dropdown, spinbutton { border-radius: 6px; }
        list { background-color: transparent; }
        row { border-bottom: 1px solid #33353d; }
        ",
    );
    if let Some(display) = gtk4::gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    if let Some(settings) = gtk4::Settings::default() {
        settings.set_property("gtk-application-prefer-dark-theme", true);
    }
}

fn build_ui(app: &Application, initial_url: Option<String>) -> ApplicationWindow {
    let (initial_dir, initial_concurrency) = load_settings();

    let window = ApplicationWindow::builder()
        .application(app)
        .title("NexoraGrab")
        .default_width(820)
        .default_height(680)
        .build();

    let heading = gtk4::Label::builder()
        .label("NexoraGrab")
        .xalign(0.0)
        .build();
    heading.add_css_class("nx-title");
    let subtitle = gtk4::Label::builder()
        .label("Загрузка видео и аудио через yt-dlp — только при наличии у вас права на загрузку и с соблюдением правил сервиса.")
        .xalign(0.0)
        .wrap(true)
        .build();
    subtitle.add_css_class("nx-dim");
    subtitle.set_margin_bottom(6);

    let url_entry = gtk4::Entry::builder()
        .placeholder_text("Вставьте ссылку на видео или аудио (https://…)")
        .hexpand(true)
        .build();
    let check_btn = gtk4::Button::with_label("Проверить");
    let download_btn = gtk4::Button::with_label("Скачать");
    download_btn.add_css_class("suggested-action");

    let url_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .build();
    url_row.append(&url_entry);
    url_row.append(&check_btn);
    url_row.append(&download_btn);

    let title_label = gtk4::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .visible(false)
        .build();
    let meta_label = gtk4::Label::builder()
        .xalign(0.0)
        .visible(false)
        .build();
    meta_label.add_css_class("nx-dim");

    let format_label = gtk4::Label::builder()
        .label("Формат:")
        .xalign(0.0)
        .build();
    let placeholder_list = gtk4::StringList::new(&["Сначала нажмите «Проверить»"]);
    let format_dropdown = gtk4::DropDown::builder()
        .model(&placeholder_list)
        .hexpand(true)
        .build();

    let format_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .build();
    format_row.append(&format_label);
    format_row.append(&format_dropdown);

    let folder_label_text = initial_dir.to_string_lossy().into_owned();
    let folder_label = gtk4::Label::builder()
        .label(format!("Папка сохранения: {folder_label_text}"))
        .xalign(0.0)
        .ellipsize(gtk4::pango::EllipsizeMode::Middle)
        .hexpand(true)
        .build();
    let folder_btn = gtk4::Button::with_label("Выбрать папку…");

    let concurrency_label = gtk4::Label::new(Some("Одновременных загрузок:"));
    let adjustment = gtk4::Adjustment::new(initial_concurrency as f64, 1.0, 3.0, 1.0, 1.0, 0.0);
    let concurrency_spin = gtk4::SpinButton::new(Some(&adjustment), 0.0, 0);
    concurrency_spin.set_tooltip_text(Some("Сколько загрузок выполнять одновременно"));

    let folder_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .build();
    folder_row.append(&folder_label);
    folder_row.append(&folder_btn);
    folder_row.append(&concurrency_label);
    folder_row.append(&concurrency_spin);

    let status_label = gtk4::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .label("Программа запускается…")
        .build();
    let deps_label = gtk4::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .label("Проверяем инструменты yt-dlp и FFmpeg…")
        .build();
    deps_label.add_css_class("nx-dim");
    let deps_hint = gtk4::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .visible(false)
        .build();
    deps_hint.add_css_class("nx-warn");

    // Панель плейлиста (показывается только для плейлистов).
    let playlist_list = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .hexpand(true)
        .vexpand(true)
        .build();
    let playlist_scroll = gtk4::ScrolledWindow::builder()
        .hexpand(true)
        .child(&playlist_list)
        .build();
    playlist_scroll.set_min_content_height(150);
    let playlist_placeholder = gtk4::StringList::new(&["Сначала нажмите «Проверить»"]);
    let playlist_dropdown = gtk4::DropDown::builder()
        .model(&playlist_placeholder)
        .hexpand(true)
        .build();
    let playlist_download_btn = gtk4::Button::with_label("Скачать выбранные");
    playlist_download_btn.add_css_class("suggested-action");
    let playlist_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .build();
    playlist_row.append(&playlist_dropdown);
    playlist_row.append(&playlist_download_btn);
    let playlist_panel = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .visible(false)
        .build();
    playlist_panel.append(&playlist_scroll);
    playlist_panel.append(&playlist_row);

    // Быстрый выбор записей плейлиста: все / ничего / диапазон.
    let playlist_all_btn = gtk4::Button::with_label("Выбрать все");
    let playlist_none_btn = gtk4::Button::with_label("Снять все");
    let from_label = gtk4::Label::new(Some("с"));
    let from_adj = gtk4::Adjustment::new(1.0, 1.0, 1.0, 1.0, 1.0, 0.0);
    let playlist_from_spin = gtk4::SpinButton::new(Some(&from_adj), 0.0, 0);
    let to_label = gtk4::Label::new(Some("по"));
    let to_adj = gtk4::Adjustment::new(1.0, 1.0, 1.0, 1.0, 1.0, 0.0);
    let playlist_to_spin = gtk4::SpinButton::new(Some(&to_adj), 0.0, 0);
    let playlist_range_btn = gtk4::Button::with_label("Выбрать диапазон");
    let range_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .build();
    range_row.append(&playlist_all_btn);
    range_row.append(&playlist_none_btn);
    range_row.append(&from_label);
    range_row.append(&playlist_from_spin);
    range_row.append(&to_label);
    range_row.append(&playlist_to_spin);
    range_row.append(&playlist_range_btn);
    playlist_panel.append(&range_row);

    // Строка зависимостей с кнопкой обновления yt-dlp.
    let update_btn = gtk4::Button::with_label("Обновить yt-dlp");
    update_btn.set_tooltip_text(Some(
        "Запустить yt-dlp --update. Для системного пакета может потребоваться обновление через pacman",
    ));
    deps_label.set_hexpand(true);
    let deps_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .build();
    deps_row.append(&deps_label);
    deps_row.append(&update_btn);
    let app_update_btn = gtk4::Button::with_label("Обновления NexoraGrab");
    app_update_btn.set_tooltip_text(Some(
        "Проверить на GitHub, нет ли новой версии NexoraGrab",
    ));
    deps_row.append(&app_update_btn);
    let history_btn = gtk4::Button::with_label("История");
    history_btn.set_tooltip_text(Some("Показать историю завершённых загрузок"));
    deps_row.append(&history_btn);

    // Панель истории загрузок (показывается по кнопке «История»).
    let history_list = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(4)
        .build();
    let history_scroll = gtk4::ScrolledWindow::builder()
        .hexpand(true)
        .child(&history_list)
        .build();
    history_scroll.set_min_content_height(120);
    let history_clear_btn = gtk4::Button::with_label("Очистить историю");
    history_clear_btn.set_halign(gtk4::Align::End);
    let history_panel = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .visible(false)
        .build();
    history_panel.append(&history_scroll);
    history_panel.append(&history_clear_btn);

    let tasks_heading = gtk4::Label::builder()
        .label("Очередь загрузок")
        .xalign(0.0)
        .build();
    tasks_heading.add_css_class("nx-title");

    let tasks_box = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .hexpand(true)
        .vexpand(true)
        .build();
    let tasks_scroll = gtk4::ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .child(&tasks_box)
        .build();
    tasks_scroll.set_min_content_height(180);

    let root = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(10)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
    root.append(&heading);
    root.append(&subtitle);
    root.append(&url_row);
    root.append(&title_label);
    root.append(&meta_label);
    root.append(&format_row);
    root.append(&playlist_panel);
    root.append(&folder_row);
    root.append(&status_label);
    root.append(&deps_row);
    root.append(&deps_hint);
    root.append(&history_panel);
    root.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
    root.append(&tasks_heading);
    root.append(&tasks_scroll);

    window.set_child(Some(&root));

    let (tx, rx) = mpsc::channel::<Msg>();
    let rx = Rc::new(RefCell::new(rx));

    let state: SharedState = Rc::new(RefCell::new(State {
        tasks: Vec::new(),
        rows: HashMap::new(),
        next_id: 1,
        download_dir: initial_dir,
        concurrency: initial_concurrency,
        probe: None,
        options: Vec::new(),
        playlist: None,
        playlist_options: Vec::new(),
        playlist_checks: Vec::new(),
        initial_url: initial_url.clone(),
        updating: false,
        checking_update: false,
        probing: false,
        deps_known: false,
        ytdlp: None,
        ytdlp_version: None,
        ffmpeg: None,
        children: HashMap::new(),
        cancels: HashMap::new(),
        history: history_path()
            .map(|p| yt::load_history(&p))
            .unwrap_or_default(),
        update_ready: None,
        installing_update: false,
        tray: None,
    }));

    let ui = Rc::new(Ui {
        app: app.clone(),
        url_entry,
        check_btn,
        download_btn,
        folder_btn,
        folder_label,
        title_label,
        meta_label,
        format_dropdown,
        format_row,
        playlist_panel,
        playlist_list,
        playlist_dropdown,
        playlist_download_btn,
        playlist_from_spin,
        playlist_to_spin,
        status_label,
        deps_label,
        deps_hint,
        update_btn,
        app_update_btn,
        history_btn,
        history_panel,
        history_list,
        history_clear_btn,
        tasks_box,
        concurrency_spin,
        tx,
    });

    // Ссылка из аргумента запуска (CLI / «открыть с помощью»):
    // поле заполняется сразу, проверка стартует автоматически после
    // определения зависимостей (см. обработчик DepsDone).
    if let Some(url) = &initial_url {
        ui.url_entry.set_text(url);
    }

    // Периодический опрос канала сообщений (UI не блокируется).
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        let rx_c = rx.clone();
        glib::timeout_add_local(Duration::from_millis(120), move || {
            let mut pending: Vec<Msg> = Vec::new();
            {
                let rx_ref = rx_c.borrow();
                loop {
                    match rx_ref.try_recv() {
                        Ok(msg) => pending.push(msg),
                        Err(_) => break,
                    }
                }
            }
            for msg in pending {
                handle_msg(&state_c, &ui_c, msg);
            }
            glib::ControlFlow::Continue
        });
    }

    // Проверка наличия инструментов в фоне.
    {
        let tx = ui.tx.clone();
        std::thread::spawn(move || {
            let ytdlp_path = yt::find_ytdlp();
            let ytdlp_version = yt::detect_tool(&ytdlp_path);
            let ffmpeg_version = yt::detect_tool("ffmpeg");
            let _ = tx.send(Msg::DepsDone {
                ytdlp: ytdlp_version.map(|v| (ytdlp_path.clone(), v)),
                ffmpeg: ffmpeg_version,
            });
        });
    }

    // Кнопка «Проверить».
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        ui.check_btn.connect_clicked(move |_| {
            start_probe(&state_c, &ui_c);
        });
    }
    // Enter в поле ссылки = «Проверить».
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        ui.url_entry.connect_activate(move |_| {
            start_probe(&state_c, &ui_c);
        });
    }
    // Изменение ссылки сбрасывает прошлый результат проверки.
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        ui.url_entry.connect_changed(move |_| {
            let has_result = {
                let st = state_c.borrow();
                st.probe.is_some() || st.playlist.is_some()
            };
            if has_result {
                {
                    let mut st = state_c.borrow_mut();
                    st.probe = None;
                    st.options.clear();
                    st.playlist = None;
                    st.playlist_options.clear();
                    st.playlist_checks.clear();
                }
                ui_c.title_label.set_visible(false);
                ui_c.meta_label.set_visible(false);
                ui_c.playlist_panel.set_visible(false);
                ui_c.format_row.set_visible(true);
                ui_c.download_btn.set_visible(true);
                let list = gtk4::StringList::new(&["Сначала нажмите «Проверить»"]);
                ui_c.format_dropdown.set_model(Some(&list));
                ui_c.format_dropdown.set_selected(0);
                set_status(
                    &ui_c,
                    "Ссылка изменена — выполните проверку снова.",
                    StatusKind::Info,
                );
                refresh_controls(&state_c.borrow(), &ui_c);
            }
        });
    }
    // Кнопка «Скачать».
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        ui.download_btn.connect_clicked(move |_| {
            enqueue_download(&state_c, &ui_c);
        });
    }
    // Кнопка «Скачать выбранные» для плейлиста.
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        ui.playlist_download_btn.connect_clicked(move |_| {
            enqueue_playlist_download(&state_c, &ui_c);
        });
    }
    // Быстрый выбор записей плейлиста.
    {
        let state_c = state.clone();
        playlist_all_btn.connect_clicked(move |_| {
            for check in state_c.borrow().playlist_checks.iter() {
                check.set_active(true);
            }
        });
    }
    {
        let state_c = state.clone();
        playlist_none_btn.connect_clicked(move |_| {
            for check in state_c.borrow().playlist_checks.iter() {
                check.set_active(false);
            }
        });
    }
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        playlist_range_btn.connect_clicked(move |_| {
            let from = ui_c.playlist_from_spin.value() as usize;
            let to = ui_c.playlist_to_spin.value() as usize;
            let checks = state_c.borrow().playlist_checks.clone();
            let mut flags: Vec<bool> = checks.iter().map(|c| c.is_active()).collect();
            apply_range(&mut flags, from, to);
            for (check, flag) in checks.iter().zip(flags.iter()) {
                check.set_active(*flag);
            }
        });
    }
    // Кнопка «Обновить yt-dlp».
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        ui.update_btn.connect_clicked(move |_| {
            let ytdlp = {
                let mut st = state_c.borrow_mut();
                if st.updating {
                    return;
                }
                match st.ytdlp.clone() {
                    Some(p) => {
                        st.updating = true;
                        p
                    }
                    None => {
                        set_status(
                            &ui_c,
                            "yt-dlp не найден — обновлять нечего. Установка: sudo pacman -S yt-dlp",
                            StatusKind::Error,
                        );
                        return;
                    }
                }
            };
            set_status(
                &ui_c,
                "Обновляем yt-dlp… Это может занять до нескольких минут.",
                StatusKind::Info,
            );
            refresh_controls(&state_c.borrow(), &ui_c);
            let tx = ui_c.tx.clone();
            std::thread::spawn(move || {
                let result = yt::update_ytdlp(&ytdlp);
                let _ = tx.send(Msg::YtdlpUpdateDone { result });
            });
        });
    }
    // Кнопка «Обновления NexoraGrab»: первый клик — проверка,
    // если доступна новая версия, второй клик — установка с проверкой SHA-256.
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        ui.app_update_btn.connect_clicked(move |_| {
            let ready = {
                let st = state_c.borrow();
                if st.checking_update || st.installing_update {
                    return;
                }
                st.update_ready.clone()
            };
            if let Some(info) = ready {
                let exe = match std::env::current_exe() {
                    Ok(p) => p,
                    Err(e) => {
                        set_status(
                            &ui_c,
                            &format!("Не удалось определить путь к программе: {e}"),
                            StatusKind::Error,
                        );
                        return;
                    }
                };
                {
                    let mut st = state_c.borrow_mut();
                    st.installing_update = true;
                }
                ui_c.app_update_btn
                    .set_label("Скачивание и проверка обновления…");
                set_status(
                    &ui_c,
                    "Скачиваем обновление и сверяем контрольную сумму SHA-256…",
                    StatusKind::Info,
                );
                refresh_controls(&state_c.borrow(), &ui_c);
                let work_dir = cache_dir()
                    .unwrap_or_else(|| std::env::temp_dir().join("nexoragrab-update"));
                let tx = ui_c.tx.clone();
                std::thread::spawn(move || {
                    let result = yt::install_update(&info, &exe, &work_dir);
                    let _ = tx.send(Msg::AppUpdateInstalled { result });
                });
                return;
            }
            {
                let mut st = state_c.borrow_mut();
                st.checking_update = true;
            }
            set_status(
                &ui_c,
                "Проверяем обновления NexoraGrab на GitHub…",
                StatusKind::Info,
            );
            refresh_controls(&state_c.borrow(), &ui_c);
            let tx = ui_c.tx.clone();
            std::thread::spawn(move || {
                let result = yt::fetch_latest_release();
                let _ = tx.send(Msg::AppUpdateChecked { result });
            });
        });
    }
    // Кнопка «История»: показать/скрыть панель с историей загрузок.
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        ui.history_btn.connect_clicked(move |_| {
            if ui_c.history_panel.is_visible() {
                ui_c.history_panel.set_visible(false);
            } else {
                {
                    let st = state_c.borrow();
                    rebuild_history_rows(&ui_c, &st.history);
                }
                ui_c.history_panel.set_visible(true);
            }
        });
    }
    // Кнопка «Очистить историю».
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        ui.history_clear_btn.connect_clicked(move |_| {
            {
                let mut st = state_c.borrow_mut();
                st.history.clear();
            }
            if let Some(path) = history_path() {
                std::thread::spawn(move || {
                    let _ = yt::clear_history(&path);
                });
            }
            rebuild_history_rows(&ui_c, &[]);
            set_status(&ui_c, "История загрузок очищена.", StatusKind::Info);
        });
    }
    // Перетаскивание ссылки текстом в окно (например, из адресной строки браузера).
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        let target =
            gtk4::DropTarget::new(glib::types::Type::STRING, gtk4::gdk::DragAction::COPY);
        target.connect_drop(move |_target, value, _x, _y| {
            let Ok(text) = value.get::<glib::GString>() else {
                return false;
            };
            let Some(url) = yt::extract_url_from_text(&text) else {
                return false;
            };
            ui_c.url_entry.set_text(&url);
            start_probe(&state_c, &ui_c);
            true
        });
        window.add_controller(target);
    }
    // Выбор папки.
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        let window_c = window.clone();
        ui.folder_btn.connect_clicked(move |_| {
            let dialog = gtk4::FileDialog::builder()
                .title("Папка для сохранения загрузок")
                .build();
            let state_inner = state_c.clone();
            let ui_inner = ui_c.clone();
            dialog.select_folder(
                Some(&window_c),
                None::<&gio::Cancellable>,
                move |result: Result<gio::File, glib::Error>| {
                    if let Ok(file) = result {
                        if let Some(path) = file.path() {
                            let conc = {
                                let mut st = state_inner.borrow_mut();
                                st.download_dir = path.clone();
                                st.concurrency
                            };
                            ui_inner
                                .folder_label
                                .set_text(&format!("Папка сохранения: {}", path.display()));
                            save_settings(&path, conc);
                            set_status(
                                &ui_inner,
                                &format!("Папка сохранения: {}", path.display()),
                                StatusKind::Info,
                            );
                        }
                    }
                },
            );
        });
    }
    // Число одновременных загрузок.
    {
        let state_c = state.clone();
        let ui_c = ui.clone();
        ui.concurrency_spin.connect_value_changed(move |spin| {
            let value = spin.value() as usize;
            {
                let mut st = state_c.borrow_mut();
                st.concurrency = value.clamp(1, 3);
                let dir = st.download_dir.clone();
                save_settings(&dir, st.concurrency);
            }
            scheduler(&state_c, &ui_c);
        });
    }

    // При закрытии окна останавливаем активные загрузки,
    // чтобы не оставлять работающие процессы yt-dlp в фоне.
    {
        let state_c = state.clone();
        window.connect_close_request(move |_| {
            let st = state_c.borrow();
            for task in &st.tasks {
                if task.status == TaskStatus::Running {
                    if let Some(flag) = st.cancels.get(&task.id) {
                        flag.store(true, Ordering::SeqCst);
                    }
                    if let Some(slot) = st.children.get(&task.id) {
                        if let Some(child) = slot.lock().unwrap().as_mut() {
                            let _ = child.kill();
                        }
                    }
                }
            }
            glib::Propagation::Proceed
        });
    }

    refresh_controls(&state.borrow(), &ui);
    // Иконка в трее (StatusNotifierItem); при отсутствии сессии D-Bus
    // или watcher'а молча остаётся выключенной.
    {
        let mut st = state.borrow_mut();
        st.tray = tray::init(&window);
    }
    window.present();
    window
}

fn start_probe(state: &SharedState, ui: &Rc<Ui>) {
    let url_text = ui.url_entry.text().to_string();
    let validated = match yt::validate_url(&url_text) {
        Ok(v) => v,
        Err(message) => {
            set_status(ui, &message, StatusKind::Error);
            return;
        }
    };
    let ytdlp = {
        let st = state.borrow();
        if st.probing {
            return;
        }
        match &st.ytdlp {
            Some(p) => p.clone(),
            None => {
                set_status(
                    ui,
                    "yt-dlp не найден. Установите пакет: sudo pacman -S yt-dlp",
                    StatusKind::Error,
                );
                return;
            }
        }
    };
    {
        let mut st = state.borrow_mut();
        st.probing = true;
    }
    set_status(
        ui,
        "Получаем название и доступные форматы… Это может занять до минуты.",
        StatusKind::Info,
    );
    refresh_controls(&state.borrow(), ui);

    let tx = ui.tx.clone();
    std::thread::spawn(move || {
        let result = yt::probe(&ytdlp, &validated);
        let _ = tx.send(Msg::ProbeDone { result });
    });
}

fn enqueue_download(state: &SharedState, ui: &Rc<Ui>) {
    let (probe_info, option) = {
        let st = state.borrow();
        let Some(info) = st.probe.clone() else {
            set_status(ui, "Сначала нажмите «Проверить».", StatusKind::Error);
            return;
        };
        let index = ui.format_dropdown.selected() as usize;
        let Some(option) = st.options.get(index).cloned() else {
            set_status(ui, "Выберите формат загрузки.", StatusKind::Error);
            return;
        };
        (info, option)
    };

    match add_task(state, &probe_info.title, &probe_info.url, &option) {
        Ok(()) => {
            rebuild_rows(state, ui);
            set_status(
                ui,
                &format!("«{}» добавлено в очередь.", probe_info.title),
                StatusKind::Ok,
            );
            scheduler(state, ui);
        }
        Err(message) => set_status(ui, &message, StatusKind::Error),
    }
}

fn main() -> glib::ExitCode {
    // Необязательный аргумент командной строки: ссылка или путь к файлу
    // со ссылкой (запуск из оболочки, пункт «открыть с помощью» в KDE).
    // HANDLES_COMMAND_LINE обязателен: иначе GtkApplication трактует
    // аргумент как файл для открытия и завершается с критическим сообщением.
    let pending_url: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let window_slot: Rc<RefCell<Option<ApplicationWindow>>> = Rc::new(RefCell::new(None));

    let app = Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();

    {
        let pending_c = pending_url.clone();
        app.connect_command_line(move |app, command_line| {
            let initial = command_line
                .arguments()
                .into_iter()
                .nth(1)
                .and_then(|arg| yt::resolve_initial_arg(&arg.to_string_lossy()));
            *pending_c.borrow_mut() = initial;
            app.activate();
            glib::ExitCode::SUCCESS
        });
    }
    {
        let pending_c = pending_url.clone();
        let window_c = window_slot.clone();
        app.connect_activate(move |app| {
            if let Some(window) = window_c.borrow().as_ref() {
                window.present();
                return;
            }
            load_css();
            let initial_url = pending_c.borrow_mut().take();
            let window = build_ui(app, initial_url);
            *window_c.borrow_mut() = Some(window);
        });
    }
    app.run()
}

#[cfg(test)]
mod tests {
    use super::apply_range;

    #[test]
    fn range_selection_marks_inclusive_bounds() {
        let mut flags = vec![false; 5];
        apply_range(&mut flags, 2, 4);
        assert_eq!(flags, vec![false, true, true, true, false]);
    }

    #[test]
    fn range_selection_swaps_and_clamps() {
        let mut flags = vec![false; 3];
        apply_range(&mut flags, 9, 2);
        assert_eq!(flags, vec![false, true, true]);
        let mut flags2 = vec![false; 4];
        apply_range(&mut flags2, 0, 100);
        assert_eq!(flags2, vec![true, true, true, true]);
        let mut empty: Vec<bool> = Vec::new();
        apply_range(&mut empty, 1, 5);
        assert!(empty.is_empty());
    }
}
