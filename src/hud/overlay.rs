//! Overlay Win32 natif transparent et au premier plan (WS_EX_NOACTIVATE).
//!
//! Ne vole jamais le focus clavier/souris d'un jeu plein écran et n'apparaît
//! pas dans Alt+Tab : `WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW |
//! WS_EX_NOACTIVATE` (contrainte AGENTS.md).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::sampler::Sampler;

#[cfg(windows)]
pub fn show_overlay(sampler: Arc<Sampler>, stop: Arc<AtomicBool>) {
    use std::sync::Once;
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND};
    use windows::Win32::Graphics::Gdi::HBRUSH;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetSystemMetrics, PeekMessageW, RegisterClassW,
        SetLayeredWindowAttributes, SetWindowPos, ShowWindow, CS_HREDRAW, CS_VREDRAW, LWA_ALPHA,
        MSG, PM_REMOVE, SM_CXSCREEN, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE,
        WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
        WS_VISIBLE,
    };

    static REGISTER: Once = Once::new();
    let class_name = w!("RustMadOverlayHUD");

    REGISTER.call_once(|| {
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overlay_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: HINSTANCE::default(),
            hIcon: windows::Win32::UI::WindowsAndMessaging::HICON::default(),
            hCursor: windows::Win32::UI::WindowsAndMessaging::HCURSOR::default(),
            hbrBackground: HBRUSH::default(),
            lpszMenuName: windows::core::PCWSTR::null(),
            lpszClassName: class_name,
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
    });

    let width = 360;
    let height = 240;
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let x = (screen_w - width - 20).max(10);
    let y = 30;

    let ex_style = WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;

    let hwnd_res = unsafe {
        CreateWindowExW(
            ex_style,
            class_name,
            w!("RustMAD HUD"),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            width,
            height,
            HWND::default(),
            windows::Win32::UI::WindowsAndMessaging::HMENU::default(),
            HINSTANCE::default(),
            None,
        )
    };

    let hwnd = match hwnd_res {
        Ok(h) => h,
        Err(_) => return,
    };

    unsafe {
        // Translucidité à 85%
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 220, LWA_ALPHA);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            HWND::default(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(hwnd, 1, 33, None);
    }

    // Sauvegarde globale pour le WNDPROC
    CURRENT_SAMPLER.with(|s| {
        *s.borrow_mut() = Some(sampler);
    });

    let mut msg = MSG::default();
    while !stop.load(Ordering::SeqCst) {
        unsafe {
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
                let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
    }
}

#[cfg(windows)]
std::thread_local! {
    static CURRENT_SAMPLER: std::cell::RefCell<Option<Arc<Sampler>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(windows)]
unsafe extern "system" fn overlay_wndproc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::{COLORREF, LRESULT, RECT};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DeleteDC,
        DeleteObject, EndPaint, FillRect, InvalidateRect, SelectObject, SetBkMode, SetTextColor,
        TextOutW, PAINTSTRUCT, SRCCOPY, TRANSPARENT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, GetClientRect, PostQuitMessage, WM_DESTROY, WM_PAINT, WM_TIMER,
    };

    match msg {
        WM_TIMER => {
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);

            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;

            // Double buffering GDI
            let mem_dc = CreateCompatibleDC(hdc);
            let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
            let old_bmp = SelectObject(mem_dc, mem_bmp);

            // Fond sombre
            let bg_brush = CreateSolidBrush(COLORREF(0x181212));
            let _ = FillRect(mem_dc, &rect, bg_brush);
            let _ = DeleteObject(bg_brush);

            let _ = SetBkMode(mem_dc, TRANSPARENT);

            // Titre
            let _ = SetTextColor(mem_dc, COLORREF(0x00FF88));
            let title = windows::core::w!("RustMAD Overlay HUD");
            let _ = TextOutW(mem_dc, 15, 12, title.as_wide());

            // Récupération de la télémétrie actuelle
            let snap = CURRENT_SAMPLER.with(|s| {
                s.borrow().as_ref().map(|samp| samp.snapshot()).unwrap_or_default()
            });

            // Ligne de statut connexion & Hz
            let _ = SetTextColor(mem_dc, COLORREF(0xFFFFFF));
            let conn_str = if snap.connected {
                format!("Connecté  |  {:.0} Hz  |  {:.1} ms", snap.sample_hz, snap.sweep_ms)
            } else {
                "Recherche clavier MAD68 ...".to_string()
            };
            let conn_wide: Vec<u16> = conn_str.encode_utf16().collect();
            let _ = TextOutW(mem_dc, 15, 38, &conn_wide);

            // Affichage des touches actuellement enfoncées avec jauge de millimètres
            let mut y = 68;

            let active_keys: Vec<_> = snap.keys.iter().filter(|k| k.mm > 0.20).collect();

            if active_keys.is_empty() {
                let _ = SetTextColor(mem_dc, COLORREF(0x888888));
                let idle_str = windows::core::w!("En attente d'appui touches (WASD, ...) ...");
                let _ = TextOutW(mem_dc, 15, y, idle_str.as_wide());
            } else {
                for k in active_keys.iter().take(5) {
                    let _ = SetTextColor(mem_dc, COLORREF(0x55FFFF));
                    let line = format!("{: <6} : {:.2} mm", k.name, k.mm);
                    let line_wide: Vec<u16> = line.encode_utf16().collect();
                    let _ = TextOutW(mem_dc, 15, y, &line_wide);

                    // Jauge graphique (barre horizontale)
                    let gauge_max = 160;
                    let gauge_w = ((k.mm / 3.5).clamp(0.0, 1.0) * (gauge_max as f64)) as i32;
                    let gauge_rect = RECT {
                        left: 170,
                        top: y + 2,
                        right: 170 + gauge_w,
                        bottom: y + 16,
                    };
                    let bar_brush = CreateSolidBrush(COLORREF(0x00A5FF));
                    let _ = FillRect(mem_dc, &gauge_rect, bar_brush);
                    let _ = DeleteObject(bar_brush);

                    y += 24;
                }
            }

            let _ = windows::Win32::Graphics::Gdi::BitBlt(
                hdc,
                0,
                0,
                w,
                h,
                mem_dc,
                0,
                0,
                SRCCOPY,
            );

            let _ = SelectObject(mem_dc, old_bmp);
            let _ = DeleteObject(mem_bmp);
            let _ = DeleteDC(mem_dc);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}