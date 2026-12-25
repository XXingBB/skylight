//! WeChat (Weixin) message alerts on Windows.
//!
//! Desktop WeChat 4.x does not post Windows toasts, and depending on phone
//! state may flash its taskbar button rather than open a banner. Two signals
//! cover both cases without reading chat files or message bodies:
//! 1. The unread highlight on WeChat's taskbar button (fires a quiet reminder).
//! 2. WeChat's own pop-up card when one appears (reads only conversation names
//!    in its name column via Windows' offline OCR; pixels never touch disk).

use super::{Notice, Notices};
use crate::i18n::tr;
use crate::launch;
use crate::sources::notices::WECHAT;
use crate::sources::{apps, post, Event};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use windows::core::{w, BOOL, Interface};
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::{OcrEngine, OcrResult};
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

const POLL: Duration = Duration::from_millis(450);
const IDLE: Duration = Duration::from_millis(1500);
/// Button position on the taskbar shifts as apps come and go; re-ask UIA often.
const RECT_TTL: Duration = Duration::from_secs(2);
/// Two signals for the same arrival do not post twice.
const TOGETHER: Duration = Duration::from_secs(6);
const DEDUP: Duration = Duration::from_secs(12);

pub fn start(shared: &Notices, side: u32) {
    let shared = shared.clone();
    std::thread::spawn(move || {
        unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
        let uia: Option<IUIAutomation> = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok() };
        let ocr = ocr_engine();
        let mut btn_cache: (Option<RECT>, Instant) = (None, Instant::now() - RECT_TTL);
        let mut was_flash = false;
        let mut was_on = false;
        let mut last_post: Option<Instant> = None;
        let mut last_offer = Instant::now() - Duration::from_secs(30);
        let mut seen: HashMap<isize, Instant> = HashMap::new();
        let mut recent: Vec<(String, Instant)> = vec![];
        let mut icon: Option<Option<crate::sources::media::Art>> = None;

        loop {
            let on = shared.enabled(WECHAT);
            let now = Instant::now();
            if last_offer.elapsed() > Duration::from_secs(15) {
                if let Some(path) = find_exe() {
                    shared.offer(WECHAT);
                    if icon.is_none() {
                        icon = Some(apps::icon(&path, side));
                    }
                }
                last_offer = now;
            }

            if !on {
                was_on = false;
                was_flash = false;
                seen.clear();
                recent.clear();
                last_post = None;
                shared.wait_change(IDLE);
                continue;
            }

            // Signal 1: unread highlight on the taskbar button.
            let mut flash_now = false;
            if let Some(rect) = taskbar_rect(uia.as_ref(), &mut btn_cache) {
                if let Some(lit) = taskbar_highlight(&rect) {
                    flash_now = lit;
                }
            }

            // Signal 2: a pop-up card with conversation names on it.
            let found = find_popups();
            let wx_pids = found.pids;
            seen.retain(|_, at| now.duration_since(*at) < Duration::from_secs(30));
            recent.retain(|(_, at)| now.duration_since(*at) < DEDUP);

            let mut candidates = vec![];
            for p in &found.cards {
                let key = p.hwnd.0 as usize as isize;
                if seen.insert(key, now).is_none() {
                    candidates.push(p.clone());
                }
            }
            if !was_on {
                // Pop-ups already on screen when switched on are not new.
                candidates.clear();
            }
            was_on = true;

            let mut posted = false;
            for c in candidates {
                if launch::in_front(&wx_pids) {
                    continue;
                }
                std::thread::sleep(Duration::from_millis(150));
                let names = read_names(&c.rect, ocr.as_ref());
                if names.is_empty() {
                    continue;
                }
                let sig = names.join("\n");
                if recent.iter().any(|(s, _)| s == &sig) {
                    continue;
                }
                recent.push((sig, Instant::now()));
                let body = if names.len() > 1 {
                    names[1..].join(" \u{b7} ")
                } else {
                    tr("Sent a WeChat message").into()
                };
                let title = names.into_iter().next().unwrap_or_else(|| tr("WeChat").into());
                let n = Notice {
                    id: c.exe_name,
                    title,
                    body,
                    icon: icon_for(&c.exe_path, side, &mut icon),
                    round: false,
                };
                post(Event::Notice(Box::new(n)));
                last_post = Some(Instant::now());
                posted = true;
            }

            // A newly lit taskbar highlight means unread messages arrived.
            let recent_post = last_post.is_some_and(|t| t.elapsed() < TOGETHER);
            if flash_now && !was_flash && !posted && !recent_post {
                let exe = find_exe().unwrap_or_else(|| "Weixin.exe".into());
                let n = Notice {
                    id: exe_name_of(&exe),
                    title: tr("WeChat").into(),
                    body: tr("New WeChat message").into(),
                    icon: icon_for(&exe, side, &mut icon),
                    round: false,
                };
                post(Event::Notice(Box::new(n)));
                last_post = Some(Instant::now());
            }
            was_flash = flash_now;

            shared.wait_change(POLL);
        }
    });
}

fn icon_for(path: &str, side: u32, cache: &mut Option<Option<crate::sources::media::Art>>) -> Option<crate::sources::media::Art> {
    if cache.is_none() {
        *cache = Some(apps::icon(path, side));
    }
    cache.as_ref().and_then(|c| c.clone())
}

fn exe_name_of(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Weixin.exe".into())
}

fn taskbar_rect(uia: Option<&IUIAutomation>, cache: &mut (Option<RECT>, Instant)) -> Option<RECT> {
    if cache.1.elapsed() < RECT_TTL {
        return cache.0;
    }
    cache.1 = Instant::now();
    cache.0 = unsafe { taskbar_rect_uia(uia?) };
    cache.0
}

unsafe fn taskbar_rect_uia(uia: &IUIAutomation) -> Option<RECT> {
    let tray = FindWindowW(w!("Shell_TrayWnd"), None).ok()?;
    let root = uia.ElementFromHandle(tray).ok()?;
    let cond = uia.CreateTrueCondition().ok()?;
    let all = root.FindAll(TreeScope_Descendants, &cond).ok()?;
    let n = all.Length().ok()?;
    for i in 0..n {
        let Ok(el) = all.GetElement(i) else { continue };
        let Ok(cls) = el.CurrentClassName() else { continue };
        if cls.display().to_string() != "Taskbar.TaskListButtonAutomationPeer" {
            continue;
        }
        let Ok(name) = el.CurrentName() else { continue };
        let name = name.display().to_string();
        if name.contains("\u{5faE}\u{4fe1}") || name.contains("WeChat") || name.contains("Weixin") {
            if let Ok(r) = el.CurrentBoundingRectangle() {
                if r.right > r.left && r.bottom > r.top {
                    return Some(r);
                }
            }
        }
    }
    None
}

/// Whether WeChat's taskbar button shows the unread attention colour (not hover).
fn taskbar_highlight(rect: &RECT) -> Option<bool> {
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if w < 30 || h < 30 {
        return None;
    }
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    if pt.x >= rect.left && pt.x <= rect.right && pt.y >= rect.top && pt.y <= rect.bottom {
        return Some(false);
    }
    // One strip containing button plus a reference patch to its left.
    let sw = w + 48;
    let pixels = grab_bgra(rect.left - 24, rect.top, sw, h)?;
    let (dr, dg, db) = patch_rgb(&pixels, sw, 4, 14, 8, 14);
    let (br, bg, bb) = avg_patches(&pixels, sw, &[
        (28 + 4, 14, 8, 12),
        (28 + w - 12, 14, 8, 12),
        (28 + w / 2 - 10, 4, 20, 6),
    ]);
    Some(attention_diff((dr, dg, db), (br, bg, bb)))
}

fn patch_rgb(pixels: &[u8], stride: i32, ox: i32, oy: i32, pw: i32, ph: i32) -> (f32, f32, f32) {
    avg_patches(pixels, stride, &[(ox, oy, pw, ph)])
}

fn avg_patches(pixels: &[u8], stride: i32, boxes: &[(i32, i32, i32, i32)]) -> (f32, f32, f32) {
    let (mut r, mut g, mut b, mut n) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for &(ox, oy, pw, ph) in boxes {
        for y in oy..oy + ph {
            for x in ox..ox + pw {
                let i = ((y * stride + x) * 4) as usize;
                if i + 2 < pixels.len() {
                    b += pixels[i] as f32;
                    g += pixels[i + 1] as f32;
                    r += pixels[i + 2] as f32;
                    n += 1.0;
                }
            }
        }
    }
    if n > 0.0 { (r / n, g / n, b / n) } else { (0.0, 0.0, 0.0) }
}

/// Attention highlight is strongly tinted orange/red against the taskbar theme;
/// ordinary hover changes brightness evenly and is filtered out by colour ratio.
fn attention_diff((r0, g0, b0): (f32, f32, f32), (r1, g1, b1): (f32, f32, f32)) -> bool {
    let dist = ((r1 - r0).abs() + (g1 - g0).abs() + (b1 - b0).abs()) / 3.0;
    let tint_now = (r1 - g1) - (r0 - g0);
    dist > 14.0 && tint_now > 12.0
}

fn grab_bgra(x: i32, y: i32, w: i32, h: i32) -> Option<Vec<u8>> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let mut out = vec![0u8; (w * h * 4) as usize];
    unsafe {
        let screen = GetDC(None);
        if screen.0.is_null() {
            return None;
        }
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        if mem.0.is_null() || bmp.0.is_null() {
            if !bmp.0.is_null() { let _ = DeleteObject(bmp.into()); }
            if !mem.0.is_null() { let _ = DeleteDC(mem); }
            ReleaseDC(None, screen);
            return None;
        }
        let old = SelectObject(mem, bmp.into());
        let ok = BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY).is_ok();
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let rows = GetDIBits(mem, bmp, 0, h as u32, Some(out.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        (ok && rows == h).then_some(out)
    }
}

struct Popups {
    cards: Vec<Card>,
    pids: Vec<u32>,
}

#[derive(Clone)]
struct Card {
    hwnd: HWND,
    rect: RECT,
    exe_name: String,
    exe_path: String,
}

struct Find<'a> {
    procs: &'a mut HashMap<u32, Option<(String, String)>>,
    pids: Vec<u32>,
    cards: Vec<Card>,
}

fn find_popups() -> Popups {
    let mut procs: HashMap<u32, Option<(String, String)>> = HashMap::new();
    let mut find = Find { procs: &mut procs, pids: vec![], cards: vec![] };
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&mut find as *mut _ as isize));
    }
    Popups { cards: find.cards, pids: find.pids }
}

unsafe extern "system" fn visit(window: HWND, l: LPARAM) -> BOOL {
    unsafe {
        let find = &mut *(l.0 as *mut Find);
        if !IsWindowVisible(window).as_bool() {
            return true.into();
        }
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        let info = find.procs.entry(pid).or_insert_with(|| exe_of(pid)).clone();
        let Some((stem, path)) = info else { return true.into() };
        if stem != "weixin" && stem != "wechat" {
            return true.into();
        }
        if !find.pids.contains(&pid) {
            find.pids.push(pid);
        }
        if !is_card(window) {
            return true.into();
        }
        let mut r = RECT::default();
        if GetWindowRect(window, &mut r).is_err() {
            return true.into();
        }
        find.cards.push(Card {
            hwnd: window,
            rect: r,
            exe_name: exe_name_of(&path),
            exe_path: path,
        });
        true.into()
    }
}

/// True when a visible window has the size, style and corner of WeChat's pop-up card.
fn is_card(window: HWND) -> bool {
    unsafe {
        let mut cls = [0u16; 64];
        let n = GetClassNameW(window, &mut cls);
        if n <= 0 || !String::from_utf16_lossy(&cls[..n as usize]).starts_with("Qt") {
            return false;
        }
        let ex = GetWindowLongW(window, GWL_EXSTYLE);
        if (ex as u32) & WS_EX_TOPMOST.0 == 0 || (ex as u32) & WS_EX_TOOLWINDOW.0 == 0 {
            return false;
        }
        let mut r = RECT::default();
        if GetWindowRect(window, &mut r).is_err() {
            return false;
        }
        let (w, h) = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
        let dpi = GetDpiForWindow(window).max(96) as f32 / 96.0;
        let expected = 290.0 * dpi;
        if w < expected * 0.78 || w > expected * 1.3 || h < 70.0 * dpi || h > 460.0 * dpi {
            return false;
        }
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mon = MonitorFromWindow(window, MONITOR_DEFAULTTOPRIMARY);
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let ww = (mi.rcWork.right - mi.rcWork.left) as f32;
        let wh = (mi.rcWork.bottom - mi.rcWork.top) as f32;
        let ok_x = (r.left - mi.rcWork.left) as f32 > ww * 0.45;
        let ok_bottom = r.bottom <= mi.rcWork.bottom + (12.0 * dpi) as i32
            && ((mi.rcWork.bottom - r.top) as f32) < wh * 0.7;
        ok_x && ok_bottom
    }
}

fn find_exe() -> Option<String> {
    for pid in all_wechat_pids() {
        if let Some(p) = apps::exe(pid) {
            return Some(p);
        }
    }
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        for name in ["Weixin.exe", "WeChat.exe"] {
            let sub: Vec<u16> = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\"
                .encode_utf16().chain(name.encode_utf16()).chain(std::iter::once(0)).collect();
            let mut value = [0u16; 1024];
            let mut size = size_of_val(&value) as u32;
            unsafe {
                if RegGetValueW(
                    root, windows::core::PCWSTR(sub.as_ptr()), windows::core::PCWSTR::null(), RRF_RT_REG_SZ, None,
                    Some(value.as_mut_ptr() as *mut _), Some(&mut size),
                )
                .is_ok()
                {
                    let path = String::from_utf16_lossy(&value).trim_end_matches('\0').trim_matches('"').to_string();
                    if std::path::Path::new(&path).is_file() {
                        return Some(path);
                    }
                }
            }
        }
    }
    // Weixin records its install folder in HKCU\Software\Tencent\Weixin.
    for (root, sub) in [(HKEY_CURRENT_USER, "SOFTWARE\\Tencent\\Weixin")] {
        let sub: Vec<u16> = sub.encode_utf16().chain(std::iter::once(0)).collect();
        let val: Vec<u16> = "InstallPath".encode_utf16().chain(std::iter::once(0)).collect();
        let mut buf = [0u16; 512];
        let mut size = size_of_val(&buf) as u32;
        unsafe {
            if RegGetValueW(
                root, windows::core::PCWSTR(sub.as_ptr()), windows::core::PCWSTR(val.as_ptr()),
                RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size),
            )
            .is_ok()
            {
                let folder = String::from_utf16_lossy(&buf).trim_end_matches('\0').to_string();
                let p = std::path::Path::new(&folder).join("Weixin.exe");
                if p.is_file() {
                    return Some(p.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

fn all_wechat_pids() -> Vec<u32> {
    struct P(Vec<u32>);
    unsafe extern "system" fn cb(w: HWND, l: LPARAM) -> BOOL {
        unsafe {
            let s = &mut *(l.0 as *mut P);
            let mut pid = 0;
            GetWindowThreadProcessId(w, Some(&mut pid));
            if exe_of(pid).is_some() {
                s.0.push(pid);
            }
            true.into()
        }
    }
    let mut s = P(vec![]);
    unsafe { let _ = EnumWindows(Some(cb), LPARAM(&mut s as *mut _ as isize)); }
    s.0
}

fn exe_of(pid: u32) -> Option<(String, String)> {
    let path = apps::exe(pid)?;
    let name = std::path::Path::new(&path).file_name()?.to_string_lossy().to_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name).to_string();
    (stem == "weixin" || stem == "wechat").then(|| (stem, path))
}

fn ocr_engine() -> Option<OcrEngine> {
    if let Ok(list) = OcrEngine::AvailableRecognizerLanguages() {
        for lang in &list {
            if let Ok(tag) = lang.LanguageTag() {
                let tag = tag.to_string_lossy().to_lowercase();
                if tag.starts_with("zh-hans") || tag.starts_with("zh-cn") {
                    if let Ok(e) = OcrEngine::TryCreateFromLanguage(&lang) {
                        if !e.as_raw().is_null() {
                            return Some(e);
                        }
                    }
                }
            }
        }
    }
    OcrEngine::TryCreateFromUserProfileLanguages().ok().filter(|e| !e.as_raw().is_null())
}

fn read_names(r: &RECT, engine: Option<&OcrEngine>) -> Vec<String> {
    let Some(engine) = engine else { return vec![] };
    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(220));
        }
        if let Some(names) = ocr_names(engine, r) {
            if !names.is_empty() {
                return names;
            }
        }
    }
    vec![]
}

fn ocr_names(engine: &OcrEngine, r: &RECT) -> Option<Vec<String>> {
    let w0 = r.right - r.left;
    if w0 <= 0 {
        return None;
    }
    let k = w0 as f32 / 435.0;
    let x = r.left + (112.0 * k) as i32;
    let y = r.top + (35.0 * k) as i32;
    let w = (303.0 * k).round() as i32;
    let h = ((r.bottom - r.top) as f32 - (126.0 * k)).round() as i32;
    if w <= 0 || h <= 0 {
        return None;
    }
    let (dw, dh) = (w * 2, h * 2);
    let screen_dc;
    let mem;
    let bmp;
    unsafe {
        screen_dc = GetDC(None);
        mem = CreateCompatibleDC(Some(screen_dc));
        bmp = CreateCompatibleBitmap(screen_dc, dw, dh);
        if mem.0.is_null() || bmp.0.is_null() {
            if !bmp.0.is_null() { let _ = DeleteObject(bmp.into()); }
            if !mem.0.is_null() { let _ = DeleteDC(mem); }
            ReleaseDC(None, screen_dc);
            return None;
        }
        let old = SelectObject(mem, bmp.into());
        SetStretchBltMode(mem, HALFTONE);
        StretchBlt(mem, 0, 0, dw, dh, Some(screen_dc), x, y, w, h, SRCCOPY).as_bool();
        let mut bgra = vec![0u8; (dw * dh * 4) as usize];
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: dw, biHeight: -dh, biPlanes: 1, biBitCount: 32, ..Default::default()
            },
            ..Default::default()
        };
        let rows = GetDIBits(mem, bmp, 0, dh as u32, Some(bgra.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen_dc);
        if rows != dh {
            return None;
        }
        for px in bgra.chunks_exact_mut(4) {
            px[3] = 255;
        }
        ocr_bgra(engine, &bgra, dw, dh)
    }
}

fn ocr_bgra(engine: &OcrEngine, bgra: &[u8], dw: i32, dh: i32) -> Option<Vec<String>> {
    let buffer = CryptographicBuffer::CreateFromByteArray(bgra).ok()?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, dw, dh).ok()?;
    let result: OcrResult = engine.RecognizeAsync(&bitmap).ok()?.join().ok()?;
    let mut lines: Vec<(f32, String)> = vec![];
    for line in &result.Lines().ok()? {
        let mut sum_y = 0.0f32;
        let mut n = 0f32;
        if let Ok(words) = line.Words() {
            for word in &words {
                if let Ok(b) = word.BoundingRect() {
                    sum_y += b.Y + b.Height / 2.0;
                    n += 1.0;
                }
            }
        }
        let cy = if n > 0.0 { sum_y / n } else { 0.0 };
        let text = tidy(&line.Text().map(|h| h.to_string_lossy()).unwrap_or_default());
        if keep_name(&text) {
            lines.push((cy, text));
        }
    }
    lines.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    Some(lines.into_iter().map(|(_, t)| t).collect())
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3000..=0x9fff | 0xff00..=0xffef)
}

fn tidy(text: &str) -> String {
    let chars: Vec<char> = text.trim().chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c == ' ' {
            let before = chars[..i].iter().rev().find(|c| **c != ' ').copied();
            let after = chars[i + 1..].iter().find(|c| **c != ' ').copied();
            if before.is_some_and(is_cjk) || after.is_some_and(is_cjk) {
                continue;
            }
        }
        out.push(c);
    }
    out.trim().to_string()
}

fn keep_name(text: &str) -> bool {
    if text.is_empty() || !text.chars().any(|c| c.is_alphabetic()) {
        return false;
    }
    let low = text.to_lowercase();
    !["暂不处理", "全部忽略", "全部已读", "我知道了", "snooze", "dismiss", "markallread"].contains(&low.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_spaces_between_chinese_are_closed_up() {
        assert_eq!(tidy("文 件 传 输 助 手"), "文件传输助手");
        assert_eq!(tidy("焦 佳 铭"), "焦佳铭");
        assert_eq!(tidy("Product Team"), "Product Team");
    }

    #[test]
    fn footer_buttons_and_badge_digits_are_not_names() {
        assert!(!keep_name("暂不处理"));
        assert!(!keep_name("2"));
        assert!(keep_name("文件传输助手"));
        assert!(keep_name("Product Team"));
    }

    #[test]
    fn attention_colour_distinguished_from_normal_and_hover() {
        // Measured on the user's desktop: taskbar bg vs unread highlight.
        assert!(attention_diff((244.0, 235.0, 238.0), (233.0, 175.0, 170.0)));
        assert!(!attention_diff((244.0, 235.0, 238.0), (244.0, 235.0, 238.0)));
        // Neutral hover brightens evenly without changing R-G tint much.
        assert!(!attention_diff((244.0, 235.0, 238.0), (252.0, 243.0, 246.0)));
    }

}
