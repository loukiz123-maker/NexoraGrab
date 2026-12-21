//! Ядро работы с yt-dlp: проверка ссылки, получение форматов,
//! запуск загрузки без оболочки, очередь, прогресс, ошибки.
//!
//! Безопасность:
//! - yt-dlp всегда запускается через `Command` с массивом аргументов
//!   (без `sh -c`), а ссылка передаётся после разделителя `--`,
//!   поэтому введённый пользователем текст не может стать опцией
//!   или командой оболочки.
//! - Ссылки с учётными данными маскируются перед показом в журнале.
//! - Пароли, токены и cookies не используются и не сохраняются.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use crate::json;

// ---------------------------------------------------------------------------
// Проверка ссылки и маскировка секретов
// ---------------------------------------------------------------------------

/// Проверяет пользовательскую ссылку: только http/https, без пробелов
/// и управляющих символов. Возвращает очищенную строку.
pub fn validate_url(raw: &str) -> Result<String, String> {
    let url = raw.trim();
    if url.is_empty() {
        return Err("Вставьте ссылку на видео или аудио.".to_string());
    }
    if url.len() > 4096 {
        return Err("Ссылка слишком длинная.".to_string());
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(
            "В ссылке есть пробелы или недопустимые символы. Скопируйте ссылку целиком ещё раз."
                .to_string(),
        );
    }
    let lower = url.to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &url["https://".len()..]
    } else if lower.starts_with("http://") {
        &url["http://".len()..]
    } else {
        return Err("Поддерживаются только ссылки, начинающиеся с http:// или https://".to_string());
    };
    // Хост — до первого '/', '?' или '#'.
    let host_end = rest
        .find(|c: char| c == '/' || c == '?' || c == '#')
        .unwrap_or(rest.len());
    let hostport = &rest[..host_end];
    // Отделяем userinfo (user:pass@), если он есть.
    let hostport = match hostport.rfind('@') {
        Some(at) => &hostport[at + 1..],
        None => hostport,
    };
    let host = match hostport.find(':') {
        Some(colon) => {
            let port = &hostport[colon + 1..];
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return Err("Некорректный порт в ссылке.".to_string());
            }
            &hostport[..colon]
        }
        None => hostport,
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        return Err("Некорректный адрес сайта в ссылке.".to_string());
    }
    if !host.contains('.') && host != "localhost" {
        return Err("Некорректный адрес сайта в ссылке.".to_string());
    }
    Ok(url.to_string())
}

/// Маскирует учётные данные в ссылке: `https://user:pass@host/…` → `https://***@host/…`.
/// Используется перед показом ссылки или строк yt-dlp в интерфейсе.
pub fn redact_url(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        out.push_str(&rest[..pos + 3]);
        rest = &rest[pos + 3..];
        // Ищем '@' до первого '/', '?' или '#' — это userinfo.
        let authority_end = rest
            .find(|c: char| c == '/' || c == '?' || c == '#' || c.is_whitespace())
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("***@");
                out.push_str(&authority[at + 1..]);
                rest = &rest[authority_end..];
            }
            None => {
                out.push_str(authority);
                rest = &rest[authority_end..];
            }
        }
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// Имена файлов
// ---------------------------------------------------------------------------

/// Превращает название видео в безопасное имя файла (без пути).
pub fn sanitize_stem(title: &str) -> String {
    let mut out = String::new();
    let mut last_was_space = false;
    for ch in title.chars() {
        let forbidden = matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\n' | '\r' | '\t')
            || ch.is_control();
        if forbidden {
            if !out.is_empty() && !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
            continue;
        }
        if ch == ' ' {
            if !out.is_empty() && !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
            continue;
        }
        out.push(ch);
        last_was_space = false;
    }
    let mut cleaned = out.trim().trim_end_matches(['.', ' ']).trim_start_matches('.').to_string();
    // Ограничиваем длину по символам, чтобы не резать UTF-8.
    if cleaned.chars().count() > 100 {
        cleaned = cleaned.chars().take(100).collect::<String>().trim_end().to_string();
    }
    if cleaned.is_empty() {
        "download".to_string()
    } else {
        cleaned
    }
}

#[derive(PartialEq, Debug, Clone, Copy)]
enum StemState {
    Free,
    CompletedExists,
    PartialOnly,
}

fn stem_state(dir: &Path, stem: &str) -> StemState {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return StemState::Free,
    };
    let mut partial = false;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix(stem) else {
            continue;
        };
        if !rest.starts_with('.') {
            continue;
        }
        // rest = ".mp4", ".mp4.part", ".ytdl", ".temp.mp4" и т.п.
        if rest == ".ytdl" || rest.contains(".part") || rest.starts_with(".temp.") {
            partial = true;
        } else {
            return StemState::CompletedExists;
        }
    }
    if partial {
        StemState::PartialOnly
    } else {
        StemState::Free
    }
}

/// Подбирает имя базового файла, которое не перезапишет существующий
/// готовый файл. Если есть только частичная загрузка (.part) от прошлой
/// попытки — переиспользует то же имя, чтобы yt-dlp мог продолжить её.
pub fn unique_stem(dir: &Path, title: &str) -> String {
    let base = sanitize_stem(title);
    let mut candidate = base.clone();
    let mut n = 2u32;
    loop {
        match stem_state(dir, &candidate) {
            StemState::CompletedExists => {
                candidate = format!("{base} ({n})");
                n += 1;
            }
            StemState::Free | StemState::PartialOnly => return candidate,
        }
    }
}

/// Файлы частичной загрузки для данного базового имени (.part, .ytdl).
pub fn find_partial_files(dir: &Path, stem: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(rest) = name.strip_prefix(stem) {
                if rest.starts_with('.')
                    && (rest == ".ytdl" || rest.contains(".part") || rest.starts_with(".temp."))
                {
                    out.push(entry.path());
                }
            }
        }
    }
    out.sort();
    out
}

/// Готовый файл после успешной загрузки: сначала подсказки из вывода
/// yt-dlp (Merging/ExtractAudio), затем поиск по папке по префиксу.
pub fn find_final_file(dir: &Path, stem: &str, hints: &[PathBuf]) -> Option<PathBuf> {
    for hint in hints.iter().rev() {
        let name = hint.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !name.ends_with(".part") && hint.is_file() {
            return Some(hint.clone());
        }
    }
    let mut best: Option<(u64, PathBuf)> = None;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(rest) = name.strip_prefix(stem) else { continue };
            if !rest.starts_with('.')
                || rest == ".ytdl"
                || rest.contains(".part")
                || rest.starts_with(".temp.")
            {
                continue;
            }
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let size = path.metadata().map(|m| m.len()).unwrap_or(0);
            match &best {
                Some((best_size, _)) if *best_size >= size => {}
                _ => best = Some((size, path)),
            }
        }
    }
    best.map(|(_, p)| p)
}

// ---------------------------------------------------------------------------
// Человекочитаемые величины
// ---------------------------------------------------------------------------

pub fn human_size(bytes: f64) -> String {
    const UNITS: [&str; 5] = ["Б", "КиБ", "МиБ", "ГиБ", "ТиБ"];
    let mut value = bytes.max(0.0);
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", value as i64, UNITS[unit])
    } else if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit]).replace(".0 ", " ")
    }
}

pub fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

// ---------------------------------------------------------------------------
// Проверка источника (probe)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct FormatInfo {
    pub format_id: String,
    pub ext: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub vcodec: String,
    pub acodec: String,
    pub tbr: Option<f64>,
    pub abr: Option<f64>,
    pub filesize: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct ProbeInfo {
    pub title: String,
    pub uploader: Option<String>,
    pub duration: Option<f64>,
    pub formats: Vec<FormatInfo>,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct PlaylistEntry {
    pub title: String,
    pub url: String,
    pub duration: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct PlaylistInfo {
    pub title: Option<String>,
    pub entries: Vec<PlaylistEntry>,
    pub url: String,
}

#[derive(Debug, Clone)]
pub enum ProbeOutcome {
    Single(ProbeInfo),
    Playlist(PlaylistInfo),
}

pub fn probe_args(url: &str) -> Vec<String> {
    // Без --no-playlist: одна и та же команда определяет и одиночное
    // видео, и плейлист (по полю entries в JSON).
    vec![
        "--dump-single-json".to_string(),
        "--no-warnings".to_string(),
        "--".to_string(),
        url.to_string(),
    ]
}

fn json_str(v: &json::Value, key: &str) -> Option<String> {
    v.get(key).and_then(json::Value::as_str).map(|s| s.to_string())
}

fn json_num(v: &json::Value, key: &str) -> Option<f64> {
    v.get(key).and_then(json::Value::as_f64)
}

fn parse_format(v: &json::Value) -> Option<FormatInfo> {
    let format_id = v.get("format_id")?.as_id_string()?;
    Some(FormatInfo {
        format_id,
        ext: json_str(v, "ext").unwrap_or_default(),
        width: json_num(v, "width").map(|n| n as i64),
        height: json_num(v, "height").map(|n| n as i64),
        vcodec: json_str(v, "vcodec").unwrap_or_default(),
        acodec: json_str(v, "acodec").unwrap_or_default(),
        tbr: json_num(v, "tbr"),
        abr: json_num(v, "abr"),
        filesize: json_num(v, "filesize").or_else(|| json_num(v, "filesize_approx")),
    })
}

fn parse_playlist_entry(v: &json::Value) -> Option<PlaylistEntry> {
    let url = json_str(v, "url")
        .or_else(|| json_str(v, "webpage_url"))
        .filter(|u| validate_url(u).is_ok())
        .or_else(|| {
            json_str(v, "id").map(|id| format!("https://www.youtube.com/watch?v={id}"))
        })?;
    let title = json_str(v, "title")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Без названия".to_string());
    Some(PlaylistEntry {
        title,
        url,
        duration: json_num(v, "duration"),
    })
}

/// Получает информацию об источнике через `yt-dlp --dump-single-json`.
/// Возвращает либо одиночное видео/аудио с форматами, либо плейлист
/// со списком записей. Блокирующая операция — вызывайте в отдельном потоке.
pub fn probe(ytdlp: &str, url: &str) -> Result<ProbeOutcome, String> {
    let validated = validate_url(url)?;
    let args = probe_args(&validated);
    let out = run_with_timeout(ytdlp, &args, Duration::from_secs(120))?;
    if !out.success {
        let tail = format!("{}\n{}", out.stderr, out.stdout);
        return Err(explain_error(&tail));
    }
    let value = json::parse_first(&out.stdout)
        .map_err(|e| format!("yt-dlp вернул непонятный ответ: {e}"))?;

    // Плейлист: есть непустой entries и нет собственных formats.
    let entries_arr = value.get("entries").and_then(json::Value::as_arr);
    let formats_arr = value.get("formats").and_then(json::Value::as_arr);
    let type_is_playlist = json_str(&value, "_type").as_deref() == Some("playlist");
    if type_is_playlist || (entries_arr.map(|a| !a.is_empty()).unwrap_or(false) && formats_arr.map(|a| a.is_empty()).unwrap_or(true)) {
        let entries: Vec<PlaylistEntry> = entries_arr
            .map(|arr| arr.iter().filter_map(parse_playlist_entry).collect())
            .unwrap_or_default();
        if !entries.is_empty() {
            return Ok(ProbeOutcome::Playlist(PlaylistInfo {
                title: json_str(&value, "title").filter(|s| !s.trim().is_empty()),
                entries,
                url: validated,
            }));
        }
    }

    let title = json_str(&value, "title")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Без названия".to_string());
    let uploader = json_str(&value, "uploader")
        .or_else(|| json_str(&value, "channel"))
        .filter(|s| !s.trim().is_empty());
    let formats = formats_arr
        .map(|arr| arr.iter().filter_map(parse_format).collect())
        .unwrap_or_default();
    Ok(ProbeOutcome::Single(ProbeInfo {
        title,
        uploader,
        duration: json_num(&value, "duration"),
        formats,
        url: validated,
    }))
}

// ---------------------------------------------------------------------------
// Выбор формата
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct FormatOption {
    /// Подпись для интерфейса.
    pub label: String,
    /// Значение для аргумента `-f` yt-dlp.
    pub selector: String,
    /// Извлекать аудио и конвертировать в MP3 (требуется FFmpeg).
    pub extract_mp3: bool,
}

fn has_video(f: &FormatInfo) -> bool {
    !f.vcodec.is_empty() && f.vcodec != "none"
}

fn has_audio(f: &FormatInfo) -> bool {
    !f.acodec.is_empty() && f.acodec != "none"
}

fn video_score(f: &FormatInfo) -> (f64, f64, i64) {
    let tbr = f.tbr.unwrap_or(0.0);
    let size = f.filesize.unwrap_or(0.0);
    let mp4_bonus = if f.ext == "mp4" { 1 } else { 0 };
    (tbr + size / 1_000_000.0, size, mp4_bonus)
}

/// Строит список доступных вариантов загрузки на основе реальных
/// форматов источника. MP3-конвертация предлагается только если
/// установлен FFmpeg.
pub fn build_options(formats: &[FormatInfo], has_ffmpeg: bool) -> Vec<FormatOption> {
    let mut options = Vec::new();
    options.push(FormatOption {
        label: "Лучшее доступное (видео + аудио)".to_string(),
        selector: "bv*+ba/best".to_string(),
        extract_mp3: false,
    });

    // Видео: лучший поток на каждую высоту.
    let mut by_height: BTreeMap<i64, &FormatInfo> = BTreeMap::new();
    for f in formats.iter().filter(|f| has_video(f)) {
        let Some(h) = f.height else { continue };
        if h <= 0 {
            continue;
        }
        match by_height.get(&h) {
            Some(current) if video_score(current) >= video_score(f) => {}
            _ => {
                by_height.insert(h, f);
            }
        }
    }
    for (h, f) in by_height.iter().rev() {
        let size_part = match f.filesize {
            Some(s) => format!(" · ~{}", human_size(s)),
            None => String::new(),
        };
        let selector = if has_audio(f) {
            f.format_id.clone()
        } else {
            format!("{}+ba", f.format_id)
        };
        options.push(FormatOption {
            label: format!("Видео {h}p · {}{size_part}", f.ext),
            selector,
            extract_mp3: false,
        });
    }

    // Аудио: лучший отдельный аудиопоток как есть.
    let best_audio = formats
        .iter()
        .filter(|f| has_audio(f) && !has_video(f))
        .max_by(|a, b| {
            let ka = (a.abr.unwrap_or(0.0), a.filesize.unwrap_or(0.0));
            let kb = (b.abr.unwrap_or(0.0), b.filesize.unwrap_or(0.0));
            ka.partial_cmp(&kb).unwrap_or(std::cmp::Ordering::Equal)
        });
    if let Some(f) = best_audio {
        let bitrate = match f.abr.or(f.tbr) {
            Some(b) => format!(" · {} кбит/с", b.round() as i64),
            None => String::new(),
        };
        let size_part = match f.filesize {
            Some(s) => format!(" · ~{}", human_size(s)),
            None => String::new(),
        };
        options.push(FormatOption {
            label: format!("Аудио (лучшее) · {}{bitrate}{size_part}", f.ext),
            selector: f.format_id.clone(),
            extract_mp3: false,
        });
    }

    // MP3: только при наличии FFmpeg; иначе открыто говорим, что нужно.
    if has_ffmpeg {
        options.push(FormatOption {
            label: "Аудио MP3 (конвертация через FFmpeg)".to_string(),
            selector: "ba".to_string(),
            extract_mp3: true,
        });
    }

    options
}

/// Глобальные варианты формата для плейлиста: один селектор применяется
/// к каждой записи по отдельности (с откатом к лучшему доступному).
/// Честные подписи: высота — верхняя граница, а не обещание качества.
pub fn build_playlist_options(has_ffmpeg: bool) -> Vec<FormatOption> {
    let mut options = vec![FormatOption {
        label: "Лучшее доступное для каждой записи".to_string(),
        selector: "bv*+ba/best".to_string(),
        extract_mp3: false,
    }];
    for cap in [2160, 1440, 1080, 720, 480] {
        options.push(FormatOption {
            label: format!("Видео не выше {cap}p (если доступно)"),
            selector: format!("bv*[height<={cap}]+ba/bv*+ba/best"),
            extract_mp3: false,
        });
    }
    options.push(FormatOption {
        label: "Аудио (лучшее для каждой записи)".to_string(),
        selector: "ba".to_string(),
        extract_mp3: false,
    });
    if has_ffmpeg {
        options.push(FormatOption {
            label: "Аудио MP3 (конвертация через FFmpeg)".to_string(),
            selector: "ba".to_string(),
            extract_mp3: true,
        });
    }
    options
}

// ---------------------------------------------------------------------------
// Обновление yt-dlp
// ---------------------------------------------------------------------------

/// Понятное объяснение неудачного обновления yt-dlp.
pub fn explain_update_error(tail: &str) -> String {
    let lower = tail.to_ascii_lowercase();
    if lower.contains("read-only")
        || lower.contains("readonly")
        || lower.contains("permission denied")
        || lower.contains("not a standalone")
        || lower.contains("/usr/")
    {
        return "yt-dlp установлен как системный пакет и не обновляется сам по себе. \
                Обновите его через пакетный менеджер: sudo pacman -Syu yt-dlp"
            .to_string();
    }
    if lower.contains("urlopen error")
        || lower.contains("timed out")
        || lower.contains("connection")
        || lower.contains("network")
    {
        return "Не удалось обновить yt-dlp: проблема с сетью. Проверьте интернет-соединение и попробуйте снова."
            .to_string();
    }
    explain_error(tail)
}

/// Запускает `yt-dlp --update` в фоне (вызывающий поток блокируется).
/// Возвращает новую версию при успехе.
pub fn update_ytdlp(ytdlp: &str) -> Result<String, String> {
    let out = run_with_timeout(ytdlp, &["--update".to_string()], Duration::from_secs(240))?;
    if out.success {
        detect_tool(ytdlp).ok_or_else(|| {
            "yt-dlp обновлён, но его версию не удалось определить.".to_string()
        })
    } else {
        let tail = format!("{}\n{}", out.stdout, out.stderr);
        Err(explain_update_error(&tail))
    }
}

// ---------------------------------------------------------------------------
// Проверка обновлений NexoraGrab (GitHub Releases)
// ---------------------------------------------------------------------------

pub const RELEASES_LATEST_URL: &str =
    "https://api.github.com/repos/loukiz123-maker/NexoraGrab/releases/latest";
pub const RELEASES_PAGE_URL: &str =
    "https://github.com/loukiz123-maker/NexoraGrab/releases/latest";

/// Достаёт tag_name из JSON ответа GitHub API (releases/latest).
pub fn parse_latest_release_tag(json_text: &str) -> Option<String> {
    let value = json::parse_first(json_text).ok()?;
    let tag = value.get("tag_name")?.as_str()?.trim().to_string();
    if tag.is_empty() {
        None
    } else {
        Some(tag)
    }
}

fn version_parts(v: &str) -> Vec<u64> {
    let cleaned = v.trim().trim_start_matches('v');
    cleaned
        .split(|c: char| c == '.' || c == '-' || c == '+')
        .map(|part| {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u64>().unwrap_or(0)
        })
        .collect()
}

/// Новее ли версия `latest` относительно `current` (v-префикс игнорируется).
pub fn version_is_newer(latest: &str, current: &str) -> bool {
    let a = version_parts(latest);
    let b = version_parts(current);
    let n = a.len().max(b.len());
    for i in 0..n {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        if av != bv {
            return av > bv;
        }
    }
    false
}

/// Проверяет наличие новой версии NexoraGrab через GitHub API (нужен curl).
/// Ok(Some(tag)) — доступна новая версия, Ok(None) — установлена актуальная.
pub fn check_for_update(current_version: &str) -> Result<Option<String>, String> {
    match fetch_latest_release() {
        Ok(info) if version_is_newer(&info.tag, current_version) => Ok(Some(info.tag)),
        Ok(_) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Информация о последнем релизе NexoraGrab, нужная для автообновления.
#[derive(Clone, Debug, PartialEq)]
pub struct ReleaseInfo {
    pub tag: String,
    pub asset_name: String,
    pub asset_id: u64,
    pub sums_id: u64,
}

fn release_asset_api_url(asset_id: u64) -> String {
    format!("https://api.github.com/repos/loukiz123-maker/NexoraGrab/releases/assets/{asset_id}")
}

/// Разбирает ответ GitHub API (releases/latest): тег и ассеты бинарника
/// и SHA256SUMS.txt (берутся их id — скачивание через API работает и
/// для приватного репозитория при наличии токена).
pub fn parse_release_info(json_text: &str) -> Option<ReleaseInfo> {
    let tag = parse_latest_release_tag(json_text)?;
    let value = json::parse_first(json_text).ok()?;
    let assets = value.get("assets")?.as_arr()?;
    let mut asset: Option<(String, u64)> = None;
    let mut sums_id: Option<u64> = None;
    for item in assets {
        let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(id_float) = item.get("id").and_then(|v| v.as_f64()) else {
            continue;
        };
        let id = id_float as u64;
        if name == "SHA256SUMS.txt" {
            sums_id = Some(id);
        } else if name.starts_with("nexoragrab-") && name.ends_with("-linux-x86_64") {
            asset = Some((name.to_string(), id));
        }
    }
    let (asset_name, asset_id) = asset?;
    Some(ReleaseInfo {
        tag,
        asset_name,
        asset_id,
        sums_id: sums_id?,
    })
}

/// Токен GitHub для приватного репозитория: переменные окружения
/// (NEXORAGRAB_GITHUB_TOKEN, GH_TOKEN, GITHUB_TOKEN) или `gh auth token`.
fn github_token() -> Option<String> {
    for var in ["NEXORAGRAB_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(v) = std::env::var(var) {
            let t = v.trim().to_string();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    let args = vec!["auth".to_string(), "token".to_string()];
    if let Ok(out) = run_with_timeout("gh", &args, Duration::from_secs(5)) {
        if out.success {
            let t = out.stdout.trim().to_string();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

/// Запрашивает последний релиз NexoraGrab через GitHub API (нужен curl).
pub fn fetch_latest_release() -> Result<ReleaseInfo, String> {
    fetch_latest_release_with("curl", github_token().as_deref())
}

fn fetch_latest_release_with(curl: &str, token: Option<&str>) -> Result<ReleaseInfo, String> {
    let mut args: Vec<String> = vec![
        "-fsSL".to_string(),
        "--max-time".to_string(),
        "20".to_string(),
    ];
    if let Some(t) = token {
        args.push("-H".to_string());
        args.push(format!("Authorization: Bearer {t}"));
    }
    args.push(RELEASES_LATEST_URL.to_string());
    let out = run_with_timeout(curl, &args, Duration::from_secs(30)).map_err(|_| {
        format!(
            "Не удалось выполнить проверку (нужен curl). Последняя версия: {RELEASES_PAGE_URL}"
        )
    })?;
    if !out.success {
        return Err(format!(
            "Не удалось получить информацию о релизе (для приватного репозитория нужен доступ). Последняя версия: {RELEASES_PAGE_URL}"
        ));
    }
    parse_release_info(&out.stdout).ok_or_else(|| {
        format!("GitHub вернул неожиданный ответ. Последняя версия: {RELEASES_PAGE_URL}")
    })
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 в hex (чистая реализация без внешних крейтов — для проверки
/// целостности скачанного обновления).
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        let mut f = h[5];
        let mut g = h[6];
        let mut hh = h[7];
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for x in h {
        out.push_str(&format!("{x:08x}"));
    }
    out
}

/// Достаёт контрольную сумму файла из текста SHA256SUMS.txt
/// (строки вида «<hex>  <имя>» или «<hex> *<имя>»).
pub fn parse_sha256sums(text: &str, file_name: &str) -> Option<String> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        let name = name.strip_prefix('*').unwrap_or(name);
        if name == file_name {
            return Some(hash.to_lowercase());
        }
    }
    None
}

fn curl_download_file(
    curl: &str,
    url: &str,
    dest: &Path,
    token: Option<&str>,
) -> Result<(), String> {
    let mut args: Vec<String> = vec![
        "-fsSL".to_string(),
        "--max-time".to_string(),
        "600".to_string(),
        "-H".to_string(),
        "Accept: application/octet-stream".to_string(),
    ];
    if let Some(t) = token {
        args.push("-H".to_string());
        args.push(format!("Authorization: Bearer {t}"));
    }
    args.push("-o".to_string());
    args.push(dest.to_string_lossy().into_owned());
    args.push(url.to_string());
    let out = run_with_timeout(curl, &args, Duration::from_secs(660))
        .map_err(|_| "Не удалось выполнить загрузку обновления (нужен curl).".to_string())?;
    if out.success {
        Ok(())
    } else {
        Err("Сервер вернул ошибку при скачивании файла обновления.".to_string())
    }
}

/// Скачивает релизный бинарник и SHA256SUMS.txt, сверяет контрольную
/// сумму и только при совпадении заменяет исполняемый файл программы
/// (переименование в той же папке). При любой ошибке текущий
/// бинарник не затрагивается. Возвращает установленный тег версии.
pub fn install_update(
    info: &ReleaseInfo,
    exe_path: &Path,
    work_dir: &Path,
) -> Result<String, String> {
    install_update_with(
        "curl",
        github_token().as_deref(),
        info,
        exe_path,
        work_dir,
    )
}

fn install_update_with(
    curl: &str,
    token: Option<&str>,
    info: &ReleaseInfo,
    exe_path: &Path,
    work_dir: &Path,
) -> Result<String, String> {
    std::fs::create_dir_all(work_dir)
        .map_err(|e| format!("Не удалось создать рабочую папку для обновления: {e}"))?;
    let asset_path = work_dir.join(&info.asset_name);
    let sums_path = work_dir.join("SHA256SUMS.txt");
    curl_download_file(
        curl,
        &release_asset_api_url(info.asset_id),
        &asset_path,
        token,
    )?;
    curl_download_file(
        curl,
        &release_asset_api_url(info.sums_id),
        &sums_path,
        token,
    )?;
    let bytes = std::fs::read(&asset_path)
        .map_err(|e| format!("Скачанный файл обновления не читается: {e}"))?;
    if bytes.is_empty() {
        return Err("Скачанный файл обновления пустой.".to_string());
    }
    let sums = std::fs::read_to_string(&sums_path)
        .map_err(|e| format!("Файл контрольных сумм не читается: {e}"))?;
    let expected = parse_sha256sums(&sums, &info.asset_name).ok_or_else(|| {
        "В файле контрольных сумм нет строки для загруженного файла.".to_string()
    })?;
    if !sha256_hex(&bytes).eq_ignore_ascii_case(&expected) {
        let _ = std::fs::remove_file(&asset_path);
        return Err(
            "Контрольная сумма не совпала: загрузка отклонена, программа не изменена."
                .to_string(),
        );
    }
    let exe_dir = exe_path
        .parent()
        .ok_or_else(|| "Не удалось определить папку программы.".to_string())?;
    let tmp_path = exe_dir.join(format!(".nexoragrab-update-{}", std::process::id()));
    std::fs::copy(&asset_path, &tmp_path).map_err(|e| {
        format!("Не удалось записать обновление рядом с программой (нет прав?): {e}")
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755));
    }
    std::fs::rename(&tmp_path, exe_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        format!("Не удалось заменить программу (нет прав на папку?): {e}")
    })?;
    Ok(info.tag.clone())
}

// ---------------------------------------------------------------------------
// История загрузок (локальный файл; URL хранится только отредактированным)
// ---------------------------------------------------------------------------

pub const MAX_HISTORY_RECORDS: usize = 200;

/// Одна запись истории: когда, с каким итогом, что и куда скачалось.
/// Поле url вызывающий код обязан предварительно отредактировать
/// (убрать учётные данные) через [`redact_url`].
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryRecord {
    pub ts: i64,
    pub state: String,
    pub title: String,
    pub url: String,
    pub path: String,
}

/// Текущее unix-время в секундах.
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn escape_history_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

fn unescape_history_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// TSV-строка записи: ts, state, title, url, path (поля экранированы).
pub fn history_record_line(rec: &HistoryRecord) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}",
        rec.ts,
        escape_history_field(&rec.state),
        escape_history_field(&rec.title),
        escape_history_field(&rec.url),
        escape_history_field(&rec.path)
    )
}

pub fn parse_history_line(line: &str) -> Option<HistoryRecord> {
    let parts: Vec<&str> = line.split('\t').collect();
    if parts.len() != 5 {
        return None;
    }
    let ts: i64 = parts[0].trim().parse().ok()?;
    Some(HistoryRecord {
        ts,
        state: unescape_history_field(parts[1]),
        title: unescape_history_field(parts[2]),
        url: unescape_history_field(parts[3]),
        path: unescape_history_field(parts[4]),
    })
}

/// Читает историю из файла (битые строки пропускаются).
pub fn load_history(path: &Path) -> Vec<HistoryRecord> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines().filter_map(parse_history_line).collect()
}

/// Добавляет запись в историю, обрезая файл до последних
/// [`MAX_HISTORY_RECORDS`] записей. Создаёт папку при необходимости.
pub fn append_history(path: &Path, rec: &HistoryRecord) -> std::io::Result<()> {
    let mut records = load_history(path);
    records.push(rec.clone());
    if records.len() > MAX_HISTORY_RECORDS {
        let excess = records.len() - MAX_HISTORY_RECORDS;
        records.drain(..excess);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = String::new();
    for r in &records {
        text.push_str(&history_record_line(r));
        text.push('\n');
    }
    std::fs::write(path, text)
}

/// Очищает историю (удаляет файл; отсутствие файла — не ошибка).
pub fn clear_history(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// Начальная ссылка из аргумента командной строки / файла
// ---------------------------------------------------------------------------

/// Ищет первую подходящую http/https-строку в тексте (для файлов .txt/.url).
pub fn extract_url_from_text(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c| c == '"' || c == '\'' || c == '<' || c == '>' || c == ',');
        if let Ok(url) = validate_url(cleaned) {
            return Some(url);
        }
    }
    None
}

/// Разрешает аргумент командной строки: сама ссылка либо путь к файлу,
/// содержащему ссылку (для интеграции «открыть с помощью» в файловых менеджерах).
pub fn resolve_initial_arg(arg: &str) -> Option<String> {
    if let Ok(url) = validate_url(arg) {
        return Some(url);
    }
    let path = Path::new(arg);
    if path.is_file() {
        if let Ok(text) = std::fs::read_to_string(path) {
            return extract_url_from_text(&text);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Загрузка
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DownloadSpec {
    pub ytdlp: String,
    pub url: String,
    pub dir: PathBuf,
    pub stem: String,
    pub selector: String,
    pub extract_mp3: bool,
}

#[derive(Debug, Clone)]
pub enum DlEvent {
    Progress {
        /// 0.0..=1.0, либо -1.0 если общий размер неизвестен.
        fraction: f64,
        speed: String,
        eta: String,
    },
}

#[derive(Debug)]
pub struct DlOutcome {
    pub file: Option<PathBuf>,
    pub error: Option<String>,
    pub cancelled: bool,
    pub note: String,
}

/// Аргументы скачивания. Чистая функция — тестируется без запуска процессов.
pub fn build_download_args(spec: &DownloadSpec) -> Vec<String> {
    let template = spec
        .dir
        .join(format!("{}.%(ext)s", spec.stem))
        .to_string_lossy()
        .into_owned();
    let mut args = vec![
        "--newline".to_string(),
        "--no-playlist".to_string(),
        "--no-overwrites".to_string(),
        "--no-warnings".to_string(),
        "-f".to_string(),
        spec.selector.clone(),
        "-o".to_string(),
        template,
    ];
    if spec.extract_mp3 {
        args.push("--extract-audio".to_string());
        args.push("--audio-format".to_string());
        args.push("mp3".to_string());
    }
    args.push("--".to_string());
    args.push(spec.url.clone());
    args
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProgressUpdate {
    pub fraction: f64,
    pub speed: String,
    pub eta: String,
}

/// Разбирает строку прогресса yt-dlp (вывод с `--newline`):
/// `[download]  45.2% of  25.00MiB at  1.25MiB/s ETA 00:07`.
pub fn parse_progress_line(line: &str) -> Option<ProgressUpdate> {
    if !line.contains("[download]") {
        return None;
    }
    let speed = extract_after_at(line);
    let eta = extract_eta(line);
    if let Some(pct_pos) = line.find('%') {
        let before = &line[..pct_pos];
        let token = before.split_whitespace().last()?;
        let pct: f64 = token.parse().ok()?;
        return Some(ProgressUpdate {
            fraction: (pct / 100.0).clamp(0.0, 1.0),
            speed,
            eta,
        });
    }
    // Без процента (неизвестный общий размер): "[download] 1.23MiB at 1.0MiB/s"
    if line.contains(" at ") && speed.ends_with("/s") {
        return Some(ProgressUpdate {
            fraction: -1.0,
            speed,
            eta,
        });
    }
    None
}

fn extract_after_at(line: &str) -> String {
    match line.split(" at ").nth(1) {
        Some(rest) => rest.split_whitespace().next().unwrap_or("").to_string(),
        None => String::new(),
    }
}

fn extract_eta(line: &str) -> String {
    match line.split("ETA ").nth(1) {
        Some(rest) => rest.split_whitespace().next().unwrap_or("").to_string(),
        None => String::new(),
    }
}

/// Достаёт путь готового файла из строк yt-dlp о слиянии/конвертации.
pub fn parse_destination_line(line: &str) -> Option<PathBuf> {
    if let Some(pos) = line.find("Merging formats into \"") {
        let rest = &line[pos + "Merging formats into \"".len()..];
        if let Some(end) = rest.find('"') {
            return Some(PathBuf::from(&rest[..end]));
        }
        return None;
    }
    if line.contains("[ExtractAudio]") || line.contains("[download]") {
        if let Some(pos) = line.find("Destination:") {
            let rest = line[pos + "Destination:".len()..].trim().trim_matches('"');
            if !rest.is_empty() {
                return Some(PathBuf::from(rest));
            }
        }
    }
    None
}

/// Понятное объяснение ошибки yt-dlp на русском. Вход — хвост
/// объединённого вывода (stderr + stdout).
pub fn explain_error(tail: &str) -> String {
    let lower = tail.to_ascii_lowercase();
    let has = |needle: &str| lower.contains(needle);

    if has("has already been downloaded and skipped") {
        return "Файл с таким именем уже существует в выбранной папке и не был перезаписан. \
                Выберите другую папку или переименуйте существующий файл."
            .to_string();
    }
    if has("unsupported url") {
        return "Этот сервис не поддерживается yt-dlp или ссылка ведёт не на видео/аудио."
            .to_string();
    }
    if has("private video") || has("sign in to confirm") || has("login required") || has("please sign in") {
        return "Видео приватное или для просмотра требуется вход в аккаунт. \
                NexoraGrab не использует пароли и cookies."
            .to_string();
    }
    if has("video unavailable") || has("this video is unavailable") || has("video removed") {
        return "Видео недоступно: оно удалено, приватно или ограничено для вашего региона."
            .to_string();
    }
    if has("drm") {
        return "Похоже, у этого контента есть DRM-защита. NexoraGrab не обходит DRM и защиты доступа."
            .to_string();
    }
    if has("ffmpeg") && (has("not found") || has("not recognized") || has("postprocessor") || has("merger")) {
        return "Для объединения видео и звука (или конвертации) нужен FFmpeg. \
                Установка на CachyOS: sudo pacman -S ffmpeg"
            .to_string();
    }
    if has("http error 403") || has("403: forbidden") || has("forbidden") {
        return "Сервер запретил доступ (403). Попробуйте позже или другую ссылку."
            .to_string();
    }
    if has("http error 404") || has("404: not found") {
        return "Материал не найден на сервере (404).".to_string();
    }
    if has("no video formats found") || has("no formats found") || has("requested format is not available") {
        return "yt-dlp не нашёл доступных форматов для этой ссылки. \
                Попробуйте вариант «Лучшее доступное»."
            .to_string();
    }
    if has("urlopen error")
        || has("connectionerror")
        || has("timed out")
        || has("timeout")
        || has("name or service not known")
        || has("network")
        || has("temporary failure")
    {
        return "Проблема с сетью: не удалось получить материал. Проверьте интернет-соединение и попробуйте снова."
            .to_string();
    }

    // Запасной вариант: последняя содержательная строка вывода.
    let last = tail
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .last()
        .unwrap_or("неизвестная ошибка");
    let cleaned = redact_url(last);
    let truncated: String = if cleaned.chars().count() > 240 {
        format!("{}…", cleaned.chars().take(240).collect::<String>())
    } else {
        cleaned
    };
    format!("yt-dlp сообщил: {truncated}")
}

fn partial_note(dir: &Path, stem: &str, prefix: &str) -> String {
    let partials = find_partial_files(dir, stem);
    if partials.is_empty() {
        format!("{prefix} Частичный файл не найден — временные файлы, возможно, уже удалены.")
    } else {
        let names: Vec<String> = partials
            .iter()
            .take(3)
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.to_string_lossy().into_owned())
            })
            .collect();
        format!(
            "{prefix} Частичный файл оставлен на диске и не удаляется автоматически: {}. \
             Его можно удалить вручную в папке загрузок.",
            names.join(", ")
        )
    }
}

/// Выполняет одну загрузку в текущем (рабочем) потоке.
/// `slot` — общий доступ к процессу для отмены с UI-потока.
/// События прогресса отправляются в канал неблокирующе.
pub fn run_download(
    spec: &DownloadSpec,
    cancel: Arc<AtomicBool>,
    events: mpsc::Sender<DlEvent>,
    slot: Arc<Mutex<Option<Child>>>,
) -> DlOutcome {
    let args = build_download_args(spec);
    let mut child = match Command::new(&spec.ytdlp)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return DlOutcome {
                file: None,
                error: Some(format!(
                    "Не удалось запустить yt-dlp ({}) : {e}. Проверьте, что пакет установлен: sudo pacman -S yt-dlp",
                    spec.ytdlp
                )),
                cancelled: false,
                note: String::new(),
            }
        }
    };

    let mut stdout = child.stdout.take().expect("stdout pipe");
    let mut stderr = child.stderr.take().expect("stderr pipe");
    {
        let mut guard = slot.lock().unwrap();
        *guard = Some(child);
    }

    // Поток чтения stdout: прогресс -> канал событий, подсказки путей -> результат.
    let (res_tx, res_rx) = mpsc::channel::<(Vec<PathBuf>, Vec<String>)>();
    let events_for_reader = events.clone();
    std::thread::spawn(move || {
        let mut hints: Vec<PathBuf> = Vec::new();
        let mut tail: Vec<String> = Vec::new();
        let mut buf = String::new();
        let mut reader = BufReader::new(&mut stdout);
        loop {
            buf.clear();
            match reader.read_line(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = buf.trim_end_matches(['\n', '\r']);
                    if let Some(update) = parse_progress_line(line) {
                        let _ = events_for_reader.send(DlEvent::Progress {
                            fraction: update.fraction,
                            speed: update.speed,
                            eta: update.eta,
                        });
                    }
                    if let Some(path) = parse_destination_line(line) {
                        hints.push(path);
                    }
                    tail.push(line.to_string());
                    if tail.len() > 30 {
                        tail.remove(0);
                    }
                }
            }
        }
        let _ = res_tx.send((hints, tail));
    });

    // Поток чтения stderr.
    let (err_tx, err_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut text = String::new();
        let mut buf = [0u8; 4096];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    text.push_str(&String::from_utf8_lossy(&buf[..n]));
                    // Держим только хвост, чтобы не копить бесконечно.
                    if text.len() > 64 * 1024 {
                        text.drain(..text.len() - 32 * 1024);
                    }
                }
            }
        }
        let _ = err_tx.send(text);
    });

    // Ожидание завершения с polls; отмена — флаг + kill через slot.
    let mut killed = false;
    let status: ExitStatus = loop {
        if cancel.load(Ordering::SeqCst) && !killed {
            if let Some(child) = slot.lock().unwrap().as_mut() {
                let _ = child.kill();
            }
            killed = true;
        }
        let done = {
            let mut guard = slot.lock().unwrap();
            match guard.as_mut() {
                Some(child) => child.try_wait().ok().flatten(),
                None => None,
            }
        };
        match done {
            Some(s) => break s,
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    {
        let mut guard = slot.lock().unwrap();
        *guard = None;
    }

    // Не дожидаемся reader-потоков бесконечно: при убийстве yt-dlp
    // дочерний ffmpeg может какое-то время держать pipe.
    let (hints, tail_lines) = res_rx
        .recv_timeout(Duration::from_secs(3))
        .unwrap_or_else(|_| (Vec::new(), Vec::new()));
    let stderr_text = err_rx
        .recv_timeout(Duration::from_secs(1))
        .unwrap_or_default();

    if cancel.load(Ordering::SeqCst) {
        return DlOutcome {
            file: None,
            error: None,
            cancelled: true,
            note: partial_note(
                &spec.dir,
                &spec.stem,
                "Загрузка отменена.",
            ),
        };
    }

    if status.success() {
        match find_final_file(&spec.dir, &spec.stem, &hints) {
            Some(file) => DlOutcome {
                file: Some(file),
                error: None,
                cancelled: false,
                note: String::new(),
            },
            None => DlOutcome {
                file: None,
                error: Some(
                    "yt-dlp завершился успешно, но готовый файл не найден в папке загрузки. \
                     Откройте папку и проверьте её содержимое вручную."
                        .to_string(),
                ),
                cancelled: false,
                note: String::new(),
            },
        }
    } else {
        let mut combined = stderr_text;
        combined.push('\n');
        combined.push_str(&tail_lines.join("\n"));
        let mut note = String::new();
        let partials = find_partial_files(&spec.dir, &spec.stem);
        if !partials.is_empty() {
            note = partial_note(&spec.dir, &spec.stem, "Загрузка прервалась.");
        }
        DlOutcome {
            file: None,
            error: Some(explain_error(&combined)),
            cancelled: false,
            note,
        }
    }
}

// ---------------------------------------------------------------------------
// Запуск с тайм-аутом (для проверки и определения версий)
// ---------------------------------------------------------------------------

pub struct CmdOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub fn run_with_timeout(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Result<CmdOutput, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Не удалось запустить «{program}»: {e}"))?;

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(pipe) = out_pipe.as_mut() {
            let _ = pipe.read_to_string(&mut s);
        }
        s
    });
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(pipe) = err_pipe.as_mut() {
            let _ = pipe.read_to_string(&mut s);
        }
        s
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "«{program}» не ответил за {} секунд.",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("Ошибка ожидания «{program}»: {e}")),
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    Ok(CmdOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

/// Определяет наличие инструмента и его версию (первая строка `--version`).
pub fn detect_tool(program: &str) -> Option<String> {
    let out = run_with_timeout(program, &["--version".to_string()], Duration::from_secs(10)).ok()?;
    if !out.success {
        return None;
    }
    let first = out.stdout.lines().next()?.trim().to_string();
    if first.is_empty() {
        return None;
    }
    // ffmpeg: "ffmpeg version 7.1.1 Copyright..." -> оставляем "7.1.1".
    if program.contains("ffmpeg") {
        let tokens: Vec<&str> = first.split_whitespace().collect();
        for (i, t) in tokens.iter().enumerate() {
            if *t == "version" {
                if let Some(v) = tokens.get(i + 1) {
                    return Some(v.to_string());
                }
            }
        }
    }
    Some(first.split_whitespace().next().unwrap_or(&first).to_string())
}

/// Путь к yt-dlp: сначала PATH, затем ~/.local/bin (pip --user установка).
pub fn find_ytdlp() -> String {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in path_var.split(':') {
            if dir.is_empty() {
                continue;
            }
            let candidate = Path::new(dir).join("yt-dlp");
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let candidate = Path::new(&home).join(".local/bin/yt-dlp");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "yt-dlp".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_urls() {
        assert!(validate_url("https://www.youtube.com/watch?v=abc").is_ok());
        assert!(validate_url("http://example.com/video.mp4").is_ok());
        assert!(validate_url("  https://example.com/a  ").is_ok());
        assert!(validate_url("").is_err());
        assert!(validate_url("ftp://example.com/file").is_err());
        assert!(validate_url("https://example.com/a b").is_err());
        assert!(validate_url("--help").is_err());
        assert!(validate_url("https://").is_err());
        assert!(validate_url("https://exa mple.com/").is_err());
        assert!(validate_url("https://example.com:abc/").is_err());
        assert!(validate_url("https://localhost:8080/v").is_ok());
    }

    #[test]
    fn redacts_credentials() {
        assert_eq!(
            redact_url("https://user:secret@example.com/v?x=1"),
            "https://***@example.com/v?x=1"
        );
        assert_eq!(
            redact_url("https://example.com/v"),
            "https://example.com/v"
        );
        assert_eq!(redact_url("без ссылки"), "без ссылки");
    }

    #[test]
    fn sanitizes_titles() {
        assert_eq!(sanitize_stem("Видео: что/где? *test*"), "Видео что где test");
        assert_eq!(sanitize_stem("   "), "download");
        assert_eq!(sanitize_stem("..."), "download");
        assert_eq!(sanitize_stem("Имя...   "), "Имя");
        let long = "а".repeat(150);
        assert_eq!(sanitize_stem(&long).chars().count(), 100);
    }

    #[test]
    fn unique_stem_skips_completed_but_reuses_partial() {
        let dir = std::env::temp_dir().join(format!("nexoragrab-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(unique_stem(&dir, "Ролик"), "Ролик");
        // Только частичная загрузка — имя переиспользуется (докачка).
        std::fs::write(dir.join("Ролик.mp4.part"), b"x").unwrap();
        assert_eq!(unique_stem(&dir, "Ролик"), "Ролик");
        // Готовый файл есть — нужен следующий номер.
        std::fs::write(dir.join("Ролик.mp4"), b"x").unwrap();
        assert_eq!(unique_stem(&dir, "Ролик"), "Ролик (2)");
        std::fs::write(dir.join("Ролик (2).webm"), b"x").unwrap();
        assert_eq!(unique_stem(&dir, "Ролик"), "Ролик (3)");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_progress() {
        let u = parse_progress_line("[download]  45.2% of  25.00MiB at  1.25MiB/s ETA 00:07").unwrap();
        assert!((u.fraction - 0.452).abs() < 1e-9);
        assert_eq!(u.speed, "1.25MiB/s");
        assert_eq!(u.eta, "00:07");

        let u2 = parse_progress_line("[download] 100% of  10.00MiB in 00:00:03").unwrap();
        assert!((u2.fraction - 1.0).abs() < 1e-9);

        let u3 = parse_progress_line("[download]    1.23MiB at  2.00MiB/s").unwrap();
        assert_eq!(u3.fraction, -1.0);
        assert_eq!(u3.speed, "2.00MiB/s");

        assert!(parse_progress_line("[info] something").is_none());
        assert!(parse_progress_line("[download] Destination: /tmp/x.mp4").is_none());
    }

    #[test]
    fn parses_destinations() {
        assert_eq!(
            parse_destination_line("[Merger] Merging formats into \"/home/user/Видео.mp4\""),
            Some(PathBuf::from("/home/user/Видео.mp4"))
        );
        assert_eq!(
            parse_destination_line("[ExtractAudio] Destination: /home/user/Аудио.mp3"),
            Some(PathBuf::from("/home/user/Аудио.mp3"))
        );
    }

    #[test]
    fn builds_download_args_safely() {
        let spec = DownloadSpec {
            ytdlp: "yt-dlp".to_string(),
            url: "https://example.com/watch?v=1".to_string(),
            dir: PathBuf::from("/tmp/downloads"),
            stem: "Моё видео".to_string(),
            selector: "bv*+ba/best".to_string(),
            extract_mp3: true,
        };
        let args = build_download_args(&spec);
        let dashdash = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[dashdash + 1], spec.url);
        assert!(args.iter().any(|a| a == "--extract-audio"));
        assert!(args.iter().any(|a| a.ends_with("Моё видео.%(ext)s")));
        assert!(args.iter().any(|a| a == "--no-overwrites"));
    }

    fn fmt(id: &str, ext: &str, h: Option<i64>, vc: &str, ac: &str, tbr: f64, abr: Option<f64>) -> FormatInfo {
        FormatInfo {
            format_id: id.to_string(),
            ext: ext.to_string(),
            width: h.map(|x| x * 16 / 9),
            height: h,
            vcodec: vc.to_string(),
            acodec: ac.to_string(),
            tbr: Some(tbr),
            abr,
            filesize: None,
        }
    }

    #[test]
    fn builds_options_from_formats() {
        let formats = vec![
            fmt("248", "webm", Some(1080), "vp9", "none", 2500.0, None),
            fmt("137", "mp4", Some(1080), "avc1", "none", 2000.0, None),
            fmt("18", "mp4", Some(360), "avc1", "aac", 500.0, None),
            fmt("140", "m4a", None, "none", "aac", 0.0, Some(128.0)),
            fmt("251", "webm", None, "none", "opus", 0.0, Some(160.0)),
        ];
        let opts = build_options(&formats, false);
        // Авто + 1080p + 360p + лучшее аудио; без FFmpeg нет MP3.
        assert_eq!(opts.len(), 4);
        assert_eq!(opts[1].selector, "248+ba");
        assert_eq!(opts[2].selector, "18");
        assert_eq!(opts[3].selector, "251");
        assert!(!opts.iter().any(|o| o.extract_mp3));

        let opts2 = build_options(&formats, true);
        assert_eq!(opts2.len(), 5);
        assert!(opts2.iter().any(|o| o.extract_mp3 && o.selector == "ba"));
    }

    #[test]
    fn explains_common_errors() {
        assert!(explain_error("ERROR: Unsupported URL: https://x").contains("не поддерживается"));
        assert!(explain_error("ERROR: Private video").contains("приватное"));
        assert!(explain_error("ERROR: ffmpeg not found").contains("FFmpeg"));
        assert!(explain_error("Postprocessing: ffmpeg not recognized").contains("FFmpeg"));
        assert!(explain_error("ERROR: unable to download video data: HTTP Error 403: Forbidden").contains("403"));
        assert!(explain_error("ERROR: Video unavailable").contains("недоступно"));
        let other = explain_error("ERROR: что-то странное https://user:pw@host/v");
        assert!(!other.contains("user:pw"));
        assert!(other.contains("***@"));
    }

    #[test]
    fn formats_sizes_and_durations() {
        assert_eq!(human_size(512.0), "512 Б");
        assert_eq!(human_size(1024.0), "1 КиБ");
        assert_eq!(human_size(1536.0), "1.5 КиБ");
        assert_eq!(format_duration(65.0), "1:05");
        assert_eq!(format_duration(3661.0), "1:01:01");
        assert_eq!(format_duration(0.0), "0:00");
    }

    #[test]
    fn playlist_options_are_honest() {
        let opts = build_playlist_options(false);
        assert!(opts.iter().any(|o| o.selector == "bv*+ba/best"));
        assert!(opts
            .iter()
            .any(|o| o.selector.contains("height<=1080") && o.label.contains("1080")));
        assert!(!opts.iter().any(|o| o.extract_mp3));
        let opts2 = build_playlist_options(true);
        assert!(opts2.iter().any(|o| o.extract_mp3));
    }

    #[test]
    fn extracts_url_from_text_and_file() {
        let text = "заметки\nсмотри: https://example.com/watch?v=42 тут\n";
        assert_eq!(
            extract_url_from_text(text),
            Some("https://example.com/watch?v=42".to_string())
        );
        assert_eq!(extract_url_from_text("нет ссылок здесь"), None);
        assert_eq!(
            resolve_initial_arg("https://example.com/v"),
            Some("https://example.com/v".to_string())
        );
        assert_eq!(resolve_initial_arg("--help"), None);
        assert_eq!(resolve_initial_arg("/nonexistent/path/file.txt"), None);

        let dir = std::env::temp_dir().join(format!("nexoragrab-test-arg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("link.txt");
        std::fs::write(&file, "первая строка\nhttps://example.com/from-file\n").unwrap();
        assert_eq!(
            resolve_initial_arg(&file.to_string_lossy()),
            Some("https://example.com/from-file".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explains_update_errors() {
        let msg = explain_update_error("ERROR: unable to write to read-only file system");
        assert!(msg.contains("pacman"));
        let msg2 = explain_update_error("ERROR: urlopen error timed out");
        assert!(msg2.contains("сетью"));
    }

    #[test]
    fn compares_versions_and_parses_release_tag() {
        assert!(version_is_newer("v0.2.0", "0.1.0"));
        assert!(version_is_newer("0.1.1", "0.1.0"));
        assert!(!version_is_newer("v0.1.0", "0.1.0"));
        assert!(!version_is_newer("0.0.9", "0.1.0"));
        assert!(version_is_newer("1.0", "0.9.9"));
        let json = r#"{"tag_name":"v0.2.0","name":"Release"}"#;
        assert_eq!(parse_latest_release_tag(json), Some("v0.2.0".to_string()));
        assert_eq!(parse_latest_release_tag("{}"), None);
        assert_eq!(parse_latest_release_tag("не json"), None);
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn parses_sha256sums_and_release_assets() {
        let sums = "ABCDEF  nexoragrab-v0.2.0-linux-x86_64\nd29f *other.bin\n";
        assert_eq!(
            parse_sha256sums(sums, "nexoragrab-v0.2.0-linux-x86_64"),
            Some("abcdef".to_string())
        );
        assert_eq!(parse_sha256sums(sums, "other.bin"), Some("d29f".to_string()));
        assert_eq!(parse_sha256sums(sums, "missing"), None);

        let json = r#"{"tag_name":"v0.3.0","assets":[
            {"name":"SHA256SUMS.txt","id":222,"browser_download_url":"https://example.com/sums"},
            {"name":"nexoragrab-v0.3.0-linux-x86_64","id":111,"browser_download_url":"https://example.com/bin"},
            {"name":"notes.txt","id":333}
        ]}"#;
        let info = parse_release_info(json).unwrap();
        assert_eq!(info.tag, "v0.3.0");
        assert_eq!(info.asset_name, "nexoragrab-v0.3.0-linux-x86_64");
        assert_eq!(info.asset_id, 111);
        assert_eq!(info.sums_id, 222);
        assert_eq!(parse_release_info("{}"), None);
    }

    #[test]
    fn history_lines_roundtrip_and_prune() {
        let rec = HistoryRecord {
            ts: 1_700_000_000,
            state: "done".to_string(),
            title: "Видео\tс\nпереводом\\и \\t".to_string(),
            url: "https://example.com/watch?v=1".to_string(),
            path: "/tmp/Видео\t1.mp4".to_string(),
        };
        let line = history_record_line(&rec);
        assert_eq!(parse_history_line(&line), Some(rec.clone()));
        assert_eq!(parse_history_line("кривая строка"), None);
        assert_eq!(parse_history_line("abc\tdone\tt\tu\tp"), None);

        let dir = std::env::temp_dir().join(format!("nexoragrab-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sub").join("history.tsv");
        append_history(&path, &rec).unwrap();
        for i in 0..(MAX_HISTORY_RECORDS + 5) {
            let mut r = rec.clone();
            r.ts = 1_700_000_000 + i as i64;
            append_history(&path, &r).unwrap();
        }
        let loaded = load_history(&path);
        assert_eq!(loaded.len(), MAX_HISTORY_RECORDS);
        assert_eq!(
            loaded.last().unwrap().ts,
            1_700_000_000 + (MAX_HISTORY_RECORDS + 5) as i64 - 1
        );
        clear_history(&path).unwrap();
        assert!(load_history(&path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- Интеграционные тесты с фейковым yt-dlp (только Unix) ---------------

    #[cfg(unix)]
    fn fake_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nexoragrab-fake-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn write_fake_ytdlp(dir: &Path, mode: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = format!(
            r#"#!/bin/sh
MODE="{mode}"
for a in "$@"; do
  if [ "$a" = "--version" ]; then echo "2025.01.01"; exit 0; fi
  if [ "$a" = "--update" ]; then
    if [ "$MODE" = "update_fail" ]; then echo "ERROR: read-only file system" >&2; exit 1; fi
    echo "yt-dlp is up to date (2025.01.01)"; exit 0
  fi
  if [ "$a" = "--dump-single-json" ]; then
    if [ "$MODE" = "probe_playlist" ]; then
      cat <<'JSON'
{{"_type":"playlist","title":"Мой плейлист","entries":[{{"id":"v1","title":"Первое видео","url":"https://example.com/watch?v=1","duration":61}},{{"id":"v2","title":"Второе аудио","url":"https://example.com/watch?v=2","duration":32}}]}}
JSON
    else
      cat <<'JSON'
{{"id":"abc","title":"Тестовое видео","uploader":"Канал","duration":125.0,"formats":[{{"format_id":"137","ext":"mp4","width":1920,"height":1080,"vcodec":"avc1","acodec":"none","tbr":2500}},{{"format_id":"140","ext":"m4a","vcodec":"none","acodec":"aac","abr":128}}]}}
JSON
    fi
    exit 0
  fi
done
out=""
prev=""
for a in "$@"; do
  if [ "$prev" = "-o" ]; then out="$a"; fi
  prev="$a"
done
out=$(printf %s "$out" | sed 's/%(ext)s/mp4/')
mkdir -p "$(dirname "$out")"
if [ "$MODE" = "download_fail" ]; then
  echo "ERROR: Unsupported URL: https://example.com/x" >&2
  exit 1
fi
printf '[download]  50.0%% of 10.00MiB at 1.00MiB/s ETA 00:01\n'
if [ "$MODE" = "download_slow" ]; then
  printf 'partial-data' > "$out.part"
  while true; do sleep 1; done
fi
printf '[download] 100%% of 10.00MiB in 00:00:01\n'
printf 'fake-video-bytes' > "$out"
exit 0
"#
        );
        let path = dir.join("yt-dlp-fake");
        std::fs::write(&path, script).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    fn fake_spec(ytdlp: &Path, dir: &Path) -> DownloadSpec {
        DownloadSpec {
            ytdlp: ytdlp.to_string_lossy().into_owned(),
            url: "https://example.com/watch?v=abc".to_string(),
            dir: dir.to_path_buf(),
            stem: "Видео".to_string(),
            selector: "bv*+ba/best".to_string(),
            extract_mp3: false,
        }
    }

    /// Сквозной тест с настоящим yt-dlp против локального HTTP-сервера.
    /// Работает только при NXG_REAL_YTDLP_TEST=1 (в CI); без переменной —
    /// сразу возвращается (обычный `cargo test` остаётся быстрым и офлайн).
    #[test]
    fn real_ytdlp_probe_and_download() {
        if std::env::var("NXG_REAL_YTDLP_TEST").ok().as_deref() != Some("1") {
            return;
        }
        let ytdlp = std::env::var("NXG_YTDLP_BIN").unwrap_or_else(|_| "yt-dlp".to_string());
        let url = std::env::var("NXG_TEST_URL")
            .expect("NXG_TEST_URL должен указывать на тестовый медиафайл");
        let dir = std::env::temp_dir()
            .join(format!("nexoragrab-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let outcome = probe(&ytdlp, &url).expect("probe настоящим yt-dlp");
        let info = match outcome {
            ProbeOutcome::Single(info) => info,
            other => panic!("ожидалось Single, получено: {other:?}"),
        };
        assert!(
            !info.formats.is_empty(),
            "у прямого медиа ожидается хотя бы один формат"
        );

        let spec = DownloadSpec {
            ytdlp: ytdlp.clone(),
            url: url.clone(),
            dir: dir.clone(),
            stem: sanitize_stem(&info.title),
            selector: "best".to_string(),
            extract_mp3: false,
        };
        let (ev_tx, _ev_rx) = mpsc::channel();
        let outcome = run_download(
            &spec,
            Arc::new(AtomicBool::new(false)),
            ev_tx,
            Arc::new(Mutex::new(None)),
        );
        let file = outcome
            .file
            .unwrap_or_else(|| panic!("download не нашёл файл: {:?}", outcome.error));
        let meta = std::fs::metadata(&file).expect("файл существует");
        assert!(meta.len() > 0, "файл пустой");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn fake_probe_single_and_playlist() {
        let dir = fake_test_dir("probe");
        let fake = write_fake_ytdlp(&dir, "probe_single");
        match probe(&fake.to_string_lossy(), "https://example.com/watch?v=abc").unwrap() {
            ProbeOutcome::Single(info) => {
                assert_eq!(info.title, "Тестовое видео");
                assert_eq!(info.formats.len(), 2);
            }
            other => panic!("ожидалось Single, получено: {other:?}"),
        }
        let fake_pl = write_fake_ytdlp(&dir, "probe_playlist");
        match probe(&fake_pl.to_string_lossy(), "https://example.com/playlist?list=x").unwrap() {
            ProbeOutcome::Playlist(info) => {
                assert_eq!(info.title.as_deref(), Some("Мой плейлист"));
                assert_eq!(info.entries.len(), 2);
                assert_eq!(info.entries[0].url, "https://example.com/watch?v=1");
            }
            other => panic!("ожидался Playlist, получено: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn fake_download_ok_and_fail() {
        let dir = fake_test_dir("download");
        let fake = write_fake_ytdlp(&dir, "download_ok");
        let spec = fake_spec(&fake, &dir);
        let (ev_tx, ev_rx) = mpsc::channel();
        let fractions = Arc::new(Mutex::new(Vec::<f64>::new()));
        let fractions_c = fractions.clone();
        let drain = std::thread::spawn(move || {
            for ev in ev_rx {
                let DlEvent::Progress { fraction, .. } = ev;
                fractions_c.lock().unwrap().push(fraction);
            }
        });
        let outcome = run_download(
            &spec,
            Arc::new(AtomicBool::new(false)),
            ev_tx,
            Arc::new(Mutex::new(None)),
        );
        let _ = drain.join();
        let file = outcome.file.expect("готовый файл должен найтись");
        assert!(file.is_file());
        assert_eq!(std::fs::read(&file).unwrap(), b"fake-video-bytes");
        let got = fractions.lock().unwrap();
        assert!(got.iter().any(|f| (*f - 0.5).abs() < 1e-9), "события прогресса: {got:?}");

        let fake_fail = write_fake_ytdlp(&dir, "download_fail");
        let spec_fail = fake_spec(&fake_fail, &dir);
        let (ev_tx2, _ev_rx2) = mpsc::channel();
        let outcome_fail = run_download(
            &spec_fail,
            Arc::new(AtomicBool::new(false)),
            ev_tx2,
            Arc::new(Mutex::new(None)),
        );
        assert!(outcome_fail.file.is_none());
        assert!(outcome_fail
            .error
            .unwrap_or_default()
            .contains("не поддерживается"));

        let version = update_ytdlp(&fake.to_string_lossy()).unwrap();
        assert_eq!(version, "2025.01.01");
        let fake_upd = write_fake_ytdlp(&dir, "update_fail");
        let err = update_ytdlp(&fake_upd.to_string_lossy()).unwrap_err();
        assert!(err.contains("pacman"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn fake_download_cancel_keeps_partial_note() {
        let dir = fake_test_dir("cancel");
        let fake = write_fake_ytdlp(&dir, "download_slow");
        let spec = fake_spec(&fake, &dir);
        let cancel = Arc::new(AtomicBool::new(false));
        let slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let (ev_tx, _ev_rx) = mpsc::channel();
        let spec_c = spec.clone();
        let cancel_c = cancel.clone();
        let slot_c = slot.clone();
        let worker = std::thread::spawn(move || {
            run_download(&spec_c, cancel_c, ev_tx, slot_c)
        });
        std::thread::sleep(Duration::from_millis(900));
        cancel.store(true, Ordering::SeqCst);
        if let Some(child) = slot.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
        let outcome = worker.join().expect("рабочий поток завершился");
        assert!(outcome.cancelled);
        assert!(outcome.note.contains(".part"), "note: {}", outcome.note);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn write_fake_curl(dir: &Path, good: bool, asset_path: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let sums_line = if good {
            format!(
                "h=$(sha256sum \"{}\" | cut -d' ' -f1)\n    printf '%s  nexoragrab-v9.9.9-linux-x86_64\\n' \"$h\" > \"$out\"",
                asset_path.display()
            )
        } else {
            "printf '0000000000000000000000000000000000000000000000000000000000000000  nexoragrab-v9.9.9-linux-x86_64\\n' > \"$out\""
                .to_string()
        };
        let script = format!(
            r#"#!/bin/sh
out=""
url=""
prev=""
for a in "$@"; do
  if [ "$prev" = "-o" ]; then out="$a"; fi
  case "$a" in http*) url="$a";; esac
  prev="$a"
done
case "$url" in
  *assets/222*) {sums_line} ;;
  *) printf 'FAKE-BINARY-CONTENT-123' > "$out" ;;
esac
exit 0
"#
        );
        let path = dir.join("curl-fake");
        std::fs::write(&path, script).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn fake_curl_install_update_ok_and_mismatch() {
        let dir = fake_test_dir("update");
        let work = dir.join("work");
        let asset_path = work.join("nexoragrab-v9.9.9-linux-x86_64");
        let info = ReleaseInfo {
            tag: "v9.9.9".to_string(),
            asset_name: "nexoragrab-v9.9.9-linux-x86_64".to_string(),
            asset_id: 111,
            sums_id: 222,
        };
        let exe = dir.join("nexoragrab");
        std::fs::write(&exe, "OLD-BINARY").unwrap();

        let good = write_fake_curl(&dir, true, &asset_path);
        let installed =
            install_update_with(good.to_str().unwrap(), None, &info, &exe, &work).unwrap();
        assert_eq!(installed, "v9.9.9");
        assert_eq!(std::fs::read(&exe).unwrap(), b"FAKE-BINARY-CONTENT-123");

        std::fs::write(&exe, "OLD-BINARY-2").unwrap();
        let bad = write_fake_curl(&dir, false, &asset_path);
        let err = install_update_with(bad.to_str().unwrap(), None, &info, &exe, &work).unwrap_err();
        assert!(err.contains("Контрольная сумма"), "err: {err}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"OLD-BINARY-2");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
