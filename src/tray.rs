use crate::diagnostics;
use std::sync::Mutex;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager, WebviewWindowBuilder,
};

const TRAY: &str = "quota";
#[cfg(windows)]
const SECOND_TRAY: &str = "quota-more";
pub type Slot = (String, String, String, String);
type TrayMenu = (Menu<tauri::Wry>, Vec<MenuItem<tauri::Wry>>);

#[derive(Default)]
pub struct Presentation {
    slots: Mutex<Vec<Slot>>,
    menus: Mutex<std::collections::BTreeMap<&'static str, TrayMenu>>,
    error: Mutex<Option<&'static str>>,
}

#[cfg(target_os = "macos")]
extern "C" {
    fn quota_place_window(window: *mut std::ffi::c_void, display: u32);
    fn quota_pointer_display() -> u32;
    fn quota_alert();
    fn quota_render(
        item: *mut std::ffi::c_void,
        labels: *const *const std::ffi::c_char,
        count: usize,
        description: *const std::ffi::c_char,
    ) -> bool;
}

fn show_panel(app: &AppHandle, _display: u32) -> tauri::Result<()> {
    // Serialize rapid tray clicks: only one WebView may own the "main" label.
    static OPEN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    let existing = app.get_webview_window("main");
    let action = if existing.is_some() {
        "panel_restore"
    } else {
        "panel_create"
    };
    let window = match existing {
        Some(window) => window,
        None => WebviewWindowBuilder::from_config(app, &app.config().app.windows[0])?.build()?,
    };
    window.unminimize()?;
    window.show()?;
    #[cfg(target_os = "macos")]
    {
        let panel = window.clone();
        window.run_on_main_thread(move || {
            if let Ok(raw) = panel.ns_window() {
                unsafe {
                    quota_place_window(raw, _display);
                }
            }
        })?;
    }
    window.set_focus()?;
    diagnostics::event(action, "ok");
    Ok(())
}

// Called from native UI events, while the pointer is still on the clicked display.
pub fn open(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    let display = unsafe { quota_pointer_display() };
    #[cfg(not(target_os = "macos"))]
    let display = 0;
    let app = app.clone();
    // WebView2 window creation must not block the Windows event handler.
    tauri::async_runtime::spawn_blocking(move || {
        if show_panel(&app, display).is_err() {
            diagnostics::event("panel", "open_failed");
            #[cfg(target_os = "macos")]
            let _ = app.run_on_main_thread(|| unsafe { quota_alert() });
        }
    });
}

#[cfg(not(target_os = "macos"))]
fn icon(labels: &[&str]) -> tauri::image::Image<'static> {
    const GLYPHS: [[u8; 5]; 12] = [
        [7, 5, 5, 5, 7],
        [2, 6, 2, 2, 7],
        [7, 1, 7, 4, 7],
        [7, 1, 7, 1, 7],
        [5, 5, 7, 1, 1],
        [7, 4, 7, 1, 7],
        [7, 4, 7, 5, 7],
        [7, 1, 1, 1, 1],
        [7, 5, 7, 5, 7],
        [7, 5, 7, 1, 7],
        [0, 0, 7, 0, 0],
        [1, 2, 4, 2, 1],
    ];
    const COMPACT: [[u8; 3]; 12] = [
        [7, 5, 7],
        [2, 6, 2],
        [3, 2, 6],
        [7, 3, 7],
        [5, 7, 1],
        [6, 2, 3],
        [4, 7, 7],
        [7, 1, 1],
        [7, 7, 7],
        [7, 7, 1],
        [0, 7, 0],
        [1, 6, 1],
    ];
    // Draw on a grid aligned with the 16 px notification area at 100% DPI.
    let mut rgba = vec![0; 48 * 48 * 4];
    let mut pixel = |x, y, color: [u8; 4]| {
        for dy in 0..3 {
            for dx in 0..3 {
                let offset = 4 * ((y * 3 + dy) * 48 + x * 3 + dx);
                rgba[offset..offset + 4].copy_from_slice(&color);
            }
        }
    };
    let band_height = 16 / labels.len();
    for (band, label) in labels.iter().enumerate() {
        for y in 0..band_height {
            for x in 0..16 {
                let color = if band == 0 {
                    [31, 41, 55, 255]
                } else {
                    [27, 64, 85, 255]
                };
                pixel(x, band * band_height + y, color);
            }
        }
        let values: Vec<_> = label.split('/').take(2).collect();
        let single = values.len() == 1;
        let row_height = band_height / values.len();
        for (row, value) in values.into_iter().enumerate() {
            let digits: Vec<_> = value
                .trim_end_matches('%')
                .chars()
                .take(3)
                .map(|c| match c {
                    '0'..='9' => c as usize - '0' as usize,
                    '<' => 11,
                    _ => 10,
                })
                .collect();
            if digits.is_empty() {
                continue;
            }
            let scale = if row_height == 16 && digits.len() <= 2 {
                2
            } else {
                1
            };
            let width = (digits.len() * 4 - 1) * scale;
            let left = if single {
                (16 - width) / 2
            } else if row == 0 {
                1
            } else {
                15 - width
            };
            let height = if row_height < 5 { 3 } else { 5 };
            let top = band * band_height + row * row_height + (row_height - height * scale) / 2;
            let ink = if row == 0 {
                [255; 4]
            } else {
                [152, 224, 255, 255]
            };
            for (i, digit) in digits.into_iter().enumerate() {
                let glyph: &[u8] = if height == 3 {
                    &COMPACT[digit]
                } else {
                    &GLYPHS[digit]
                };
                for (y, &bits) in glyph.iter().enumerate() {
                    for x in 0..3 {
                        if bits & (4 >> x) != 0 {
                            for dy in 0..scale {
                                for dx in 0..scale {
                                    pixel(
                                        left + (4 * i + x) * scale + dx,
                                        top + y * scale + dy,
                                        ink,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    tauri::image::Image::new_owned(rgba, 48, 48)
}

fn register(app: &AppHandle, id: &'static str) -> tauri::Result<()> {
    if app.tray_by_id(id).is_some() {
        return Ok(());
    }
    let heading = MenuItem::with_id(app, format!("{id}-remaining"), "—", false, None::<&str>)?;
    let headings = vec![heading];
    let show = MenuItem::with_id(app, "show", "상세 창 열기", true, None::<&str>)?;
    let logs = MenuItem::with_id(app, "logs", "시작 로그 폴더 열기", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "종료", true, None::<&str>)?;
    let menu = Menu::new(app)?;
    menu.append(&headings[0])?;
    #[cfg(windows)]
    let headings = if id == SECOND_TRAY {
        let extra = MenuItem::with_id(app, "quota-third-remaining", "—", false, None::<&str>)?;
        vec![headings[0].clone(), extra]
    } else {
        headings
    };
    menu.append_items(&[&show, &logs, &quit])?;
    let builder = TrayIconBuilder::with_id(id)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip("Codex 계정 한도 —");
    // Menu events are dispatched globally, so register the handler once.
    let builder = if id == TRAY {
        builder.on_menu_event(|app, event| match event.id.as_ref() {
            "show" => open(app),
            "logs" => {
                if open_logs().is_err() {
                    diagnostics::event("logs", "open_failed");
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
    } else {
        builder
    };
    let builder = builder.on_tray_icon_event(|tray, event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            open(tray.app_handle());
        }
    });
    #[cfg(target_os = "macos")]
    let builder = builder.title("—");
    #[cfg(not(target_os = "macos"))]
    let builder = builder.icon(icon(&["—"]));
    builder.build(app)?;
    app.state::<Presentation>()
        .menus
        .lock()
        .unwrap()
        .insert(id, (menu, headings));
    diagnostics::event("tray_register", "ok");
    Ok(())
}

fn draw(app: &AppHandle) -> Result<(), &'static str> {
    let state = app.state::<Presentation>();
    let slots = state.slots.lock().unwrap().clone();
    #[cfg(windows)]
    {
        draw_windows(app, TRAY, &slots[..slots.len().min(1)])?;
        if slots.len() >= 2 {
            draw_windows(app, SECOND_TRAY, &slots[1..slots.len().min(3)])?;
            if let Some(tray) = app.tray_by_id(SECOND_TRAY) {
                tray.set_visible(true)
                    .map_err(|_| "icon_visibility_failed")?;
            }
        } else if let Some(tray) = app.tray_by_id(SECOND_TRAY) {
            tray.set_visible(false)
                .map_err(|_| "icon_visibility_failed")?;
        }
        Ok(())
    }
    #[cfg(not(windows))]
    draw_single(app, &state, &slots)
}

#[cfg(windows)]
fn draw_windows(app: &AppHandle, id: &'static str, slots: &[Slot]) -> Result<(), &'static str> {
    register(app, id).map_err(|_| "register_failed")?;
    let tray = app.tray_by_id(id).ok_or("tray_missing")?;
    let state = app.state::<Presentation>();
    let fallback = "Codex Reset · 고정 계정 없음";
    let (menu, headings) = &state.menus.lock().unwrap()[id];
    headings[0]
        .set_text(slots.first().map_or(fallback, |s| &s.2))
        .map_err(|_| "menu_title_failed")?;
    if let [_, second] = headings.as_slice() {
        let items = menu.items().map_err(|_| "menu_items_failed")?;
        let extra_visible = items.iter().any(|item| item.id() == second.id());
        match (slots.get(1), extra_visible) {
            (Some(slot), visible) => {
                second.set_text(&slot.2).map_err(|_| "menu_title_failed")?;
                if !visible {
                    menu.insert(second, 1).map_err(|_| "menu_items_failed")?;
                }
            }
            (None, true) => menu.remove(second).map_err(|_| "menu_items_failed")?,
            (None, false) => {}
        }
    }
    let tooltip = match slots {
        [] => fallback.to_owned(),
        [slot] if slot.2.encode_utf16().count() <= 127 => slot.2.clone(),
        _ => slots
            .iter()
            .map(|s| s.3.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let mut units = 0;
    let tooltip: String = tooltip
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 127
        })
        .collect();
    tray.set_tooltip(Some(tooltip))
        .map_err(|_| "tooltip_failed")?;
    let mut labels: Vec<_> = slots.iter().map(|s| s.1.as_str()).collect();
    if labels.is_empty() {
        labels.push("—");
    }
    tray.set_icon(Some(icon(&labels)))
        .map_err(|_| "icon_failed")
}

#[cfg(not(windows))]
fn draw_single(app: &AppHandle, state: &Presentation, slots: &[Slot]) -> Result<(), &'static str> {
    let tray = app.tray_by_id(TRAY).ok_or("tray_missing")?;
    let tooltip = if slots.is_empty() {
        "Codex Reset · 계정 확인 대기".to_string()
    } else {
        slots
            .iter()
            .map(|slot| slot.2.as_str())
            .collect::<Vec<_>>()
            .join(" · ")
    };
    if let Some((_, headings)) = state.menus.lock().unwrap().get(TRAY) {
        let heading = &headings[0];
        heading
            .set_text(&tooltip)
            .map_err(|_| "menu_title_failed")?;
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        let mut labels: Vec<_> = slots
            .iter()
            .take(3)
            .map(|slot| CString::new(slot.1.as_str()))
            .collect::<Result<_, _>>()
            .map_err(|_| "label_invalid")?;
        if labels.is_empty() {
            labels.push(c"—".to_owned());
        }
        let tooltip = CString::new(tooltip.replace('\0', " ")).map_err(|_| "label_invalid")?;
        let rendered = tray
            .with_inner_tray_icon(move |inner| {
                let Some(item) = inner.ns_status_item() else {
                    return false;
                };
                let ptrs: Vec<_> = labels.iter().map(|s| s.as_ptr()).collect();
                unsafe {
                    quota_render(
                        &*item as *const _ as *mut std::ffi::c_void,
                        ptrs.as_ptr(),
                        ptrs.len(),
                        tooltip.as_ptr(),
                    )
                }
            })
            .map_err(|_| "title_failed")?;
        if !rendered {
            return Err("title_failed");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let value = slots.first().map_or("—", |slot| &slot.1);
        tray.set_icon(Some(icon(&[value])))
            .map_err(|_| "icon_failed")?;
        tray.set_tooltip(Some(&tooltip))
            .map_err(|_| "tooltip_failed")?;
    }
    Ok(())
}

fn recover(app: &AppHandle) -> Result<(), &'static str> {
    let result = (|| {
        register(app, TRAY).map_err(|_| "register_failed")?;
        if app.tray_by_id(TRAY).is_none() {
            return Err("tray_missing");
        }
        diagnostics::event("tray_lookup", "ok");
        draw(app)?;
        diagnostics::event("tray_title", "ok");
        Ok(())
    })();
    *app.state::<Presentation>().error.lock().unwrap() = result.err();
    if let Err(code) = result {
        diagnostics::event("tray", code);
    }
    result
}

pub fn setup(app: &AppHandle) {
    app.manage(Presentation::default());
    let failed = recover(app).is_err() && recover(app).is_err();
    if failed || cfg!(target_os = "linux") {
        open(app);
    }
}

pub fn update_accounts(app: &AppHandle, slots: &[Slot]) {
    let state = app.state::<Presentation>();
    let mut current = state.slots.lock().unwrap();
    if current.as_slice() == slots {
        return;
    }
    current.clear();
    current.extend_from_slice(slots);
    drop(current);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Err(code) = draw(&handle) {
            if handle
                .state::<Presentation>()
                .error
                .lock()
                .unwrap()
                .is_none()
            {
                diagnostics::event("tray_update", code);
                if recover(&handle).is_err() {
                    open(&handle);
                }
            }
        }
    });
}

#[tauri::command]
pub fn diagnostic_status(app: AppHandle) -> serde_json::Value {
    let state = app.state::<Presentation>();
    let error = *state.error.lock().unwrap();
    serde_json::json!({"version":diagnostics::VERSION,"build":diagnostics::VERSION,"trayError":error,
        "dataAvailable":app.try_state::<crate::Desktop>().is_some()})
}
#[tauri::command]
pub fn open_logs() -> Result<(), String> {
    let dir = diagnostics::folder().ok_or("로그 위치를 찾을 수 없습니다.")?;
    open::that_detached(dir).map_err(|_| "로그 폴더를 열지 못했습니다.".into())
}
#[tauri::command]
pub fn retry_tray(app: AppHandle) -> Result<(), String> {
    recover(&app).map_err(|_| "메뉴 막대 항목을 만들지 못했습니다.".into())
}
#[tauri::command]
pub fn quit_app(app: AppHandle) {
    app.exit(0);
}

#[cfg(all(test, windows))]
mod tests {
    use super::icon;

    #[test]
    fn quota_icons_keep_both_windows_and_the_split_band() {
        let baseline = icon(&["—/—"]);
        let bytes = baseline.rgba();
        for label in ["0/75", "100/100", "<1/—", "—/75"] {
            let image = icon(&[label]);
            let (top, bottom) = image.rgba().split_at(48 * 24 * 4);
            let (empty_top, empty_bottom) = bytes.split_at(top.len());
            assert_eq!(top == empty_top, label.starts_with('—'), "{label}");
            assert_eq!(bottom == empty_bottom, label.ends_with('—'), "{label}");
        }
        let split = icon(&["100/100", "<1/—"]);
        let changed_second = icon(&["100/100", "—/75"]);
        let split_at = 48 * 24 * 4;
        assert_eq!(
            &split.rgba()[..split_at],
            &changed_second.rgba()[..split_at]
        );
        assert_ne!(
            &split.rgba()[split_at..],
            &changed_second.rgba()[split_at..]
        );
    }
}
