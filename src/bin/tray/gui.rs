//! Icono de la bandeja con la API de Windows (Shell_NotifyIcon): menú, doble clic para abrir el
//! panel y avisos. Una ventana oculta recibe los mensajes del icono; un hilo aparte consulta al
//! agente cada 5 segundos y le pasa el resultado.

use std::cell::RefCell;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, HICON, ICONINFO, MB_ICONWARNING,
    MB_OK, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SM_CXSMICON, SW_HIDE, SW_SHOWNORMAL, SetForegroundWindow, SetMenuDefaultItem,
    SetProcessDPIAware, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP,
    WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

use crate::icon::{AMBER, GREEN, RED, render};
use crate::status::{self, Light, Status, describe, truncate};

const WM_TRAY: u32 = WM_APP + 1;
const WM_STATUS: u32 = WM_APP + 2;
const ID_OPEN: usize = 1;
const ID_LOGS: usize = 2;
const ID_RESTART: usize = 3;
const ID_HIDE: usize = 4;
const TITLE: &str = "TPV Print Service";

/// Mensaje que Windows envía cuando el Explorador se reinicia: hay que volver a poner el icono.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

struct Tray {
    icons: [HICON; 3],
    current: HICON,
    tip: String,
    status_text: String,
    error_text: Option<String>,
    update_text: Option<String>,
    first: bool,
    was_reachable: bool,
    last_failed: i64,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let src: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..src.len()].copy_from_slice(&src);
    dst[src.len()] = 0;
}

pub fn message_box(text: &str) {
    let (t, c) = (wide(text), wide(TITLE));
    // SAFETY: cadenas terminadas en 0 que viven hasta que vuelve la llamada.
    unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_OK | MB_ICONWARNING) };
}

pub fn run() -> ExitCode {
    // SAFETY: llamadas de inicialización sin punteros propios salvo cadenas terminadas en 0.
    unsafe {
        SetProcessDPIAware();
        let mutex_name = wide("Local\\TPVPrintServiceTray");
        let mutex = CreateMutexW(std::ptr::null(), 1, mutex_name.as_ptr());
        if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            return ExitCode::SUCCESS; // ya hay un icono en esta sesión
        }

        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide("TPVPrintTrayWindow");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
        };
        RegisterClassW(&wc);
        let title = wide(TITLE);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return ExitCode::from(1);
        }
        TASKBAR_CREATED.store(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()), Ordering::Relaxed);

        let size = GetSystemMetrics(SM_CXSMICON).max(16) as u32;
        let icons = [make_icon(size, GREEN), make_icon(size, AMBER), make_icon(size, RED)];
        TRAY.with_borrow_mut(|t| {
            *t = Some(Tray {
                icons,
                current: icons[1],
                tip: TITLE.into(),
                status_text: "Comprobando…".into(),
                error_text: None,
                update_text: None,
                first: true,
                was_reachable: true,
                last_failed: 0,
            })
        });
        notify(hwnd, NIM_ADD);

        // Una consulta a la vez, fuera del hilo de la interfaz.
        let target = hwnd as isize;
        std::thread::spawn(move || {
            let client = status::client();
            loop {
                let s = Box::into_raw(Box::new(status::fetch(&client)));
                if PostMessageW(target as HWND, WM_STATUS, 0, s as LPARAM) == 0 {
                    drop(Box::from_raw(s)); // la ventana ya no existe
                    return;
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        });

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        for icon in icons {
            DestroyIcon(icon);
        }
    }
    ExitCode::SUCCESS
}

/// Añade o actualiza el icono con el estado guardado.
fn notify(hwnd: HWND, message: u32) {
    let Some((icon, tip)) = TRAY.with_borrow(|t| t.as_ref().map(|t| (t.current, t.tip.clone()))) else { return };
    // SAFETY: estructura inicializada a cero y rellenada; Shell_NotifyIconW solo la lee.
    unsafe {
        let mut d: NOTIFYICONDATAW = std::mem::zeroed();
        d.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        d.hWnd = hwnd;
        d.uID = 1;
        d.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        d.uCallbackMessage = WM_TRAY;
        d.hIcon = icon;
        copy_wide(&mut d.szTip, &tip);
        Shell_NotifyIconW(message, &d);
    }
}

fn balloon(hwnd: HWND, title: &str, text: &str, error: bool) {
    // SAFETY: como en `notify`.
    unsafe {
        let mut d: NOTIFYICONDATAW = std::mem::zeroed();
        d.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        d.hWnd = hwnd;
        d.uID = 1;
        d.uFlags = NIF_INFO;
        copy_wide(&mut d.szInfoTitle, title);
        copy_wide(&mut d.szInfo, text);
        d.dwInfoFlags = if error { NIIF_ERROR } else { NIIF_INFO };
        d.Anonymous.uTimeout = 8000;
        Shell_NotifyIconW(NIM_MODIFY, &d);
    }
}

fn remove_icon(hwnd: HWND) {
    // SAFETY: como en `notify`.
    unsafe {
        let mut d: NOTIFYICONDATAW = std::mem::zeroed();
        d.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        d.hWnd = hwnd;
        d.uID = 1;
        Shell_NotifyIconW(NIM_DELETE, &d);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            match (lparam & 0xffff) as u32 {
                WM_LBUTTONDBLCLK => open_panel(),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_STATUS => {
            // SAFETY: puntero creado con Box::into_raw en el hilo de consulta, solo se recibe aquí.
            let s = unsafe { Box::from_raw(lparam as *mut Status) };
            apply(hwnd, &s);
            0
        }
        WM_DESTROY => {
            remove_icon(hwnd);
            // SAFETY: sin parámetros de puntero.
            unsafe { PostQuitMessage(0) };
            0
        }
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            notify(hwnd, NIM_ADD);
            0
        }
        // SAFETY: los parámetros son los que ha recibido el procedimiento de ventana.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn apply(hwnd: HWND, s: &Status) {
    let (light, text) = describe(s);
    let notice = TRAY.with_borrow_mut(|t| {
        let t = t.as_mut()?;
        t.current = t.icons[match light {
            Light::Ok => 0,
            Light::Warn => 1,
            Light::Bad => 2,
        }];
        t.tip = truncate(&format!("{TITLE} · {text}"), 63);
        t.status_text = if s.reachable && s.printed > 0 { format!("{text} · {} impresos", s.printed) } else { text };
        let err = if s.reachable { s.last_error.clone() } else { s.error.clone() };
        t.error_text = err.filter(|e| !e.is_empty()).map(|e| format!("Último error: {}", truncate(&e, 90)));
        t.update_text = s
            .update_available
            .then(|| format!("Versión {} disponible (se instala sola)", s.latest.clone().unwrap_or_default()));

        let mut notice = None;
        if !t.first {
            if t.was_reachable && !s.reachable {
                notice = Some((
                    "Servicio de impresión".to_string(),
                    "El servicio de impresión no responde. Prueba a reiniciarlo desde este icono.".to_string(),
                ));
            } else if s.reachable && s.failed > t.last_failed {
                notice = Some((
                    "No se pudo imprimir".into(),
                    truncate(s.last_error.as_deref().unwrap_or("Error de impresora"), 200),
                ));
            }
        }
        if s.reachable {
            t.last_failed = s.failed;
        }
        t.was_reachable = s.reachable;
        t.first = false;
        Some(notice)
    });
    notify(hwnd, NIM_MODIFY);
    if let Some(Some((title, text))) = notice {
        balloon(hwnd, &title, &text, true);
    }
}

/// `&` en el texto de un menú marca el atajo de teclado: se duplica para que se vea tal cual.
fn menu_text(s: &str) -> Vec<u16> {
    wide(&s.replace('&', "&&"))
}

fn show_menu(hwnd: HWND) {
    let Some((status_text, error_text, update_text)) =
        TRAY.with_borrow(|t| t.as_ref().map(|t| (t.status_text.clone(), t.error_text.clone(), t.update_text.clone())))
    else {
        return;
    };
    // SAFETY: el menú se crea, se muestra y se destruye aquí; las cadenas viven hasta TrackPopupMenu.
    let cmd = unsafe {
        let menu = CreatePopupMenu();
        let mut texts = vec![menu_text(TITLE), menu_text(&status_text)];
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, texts[0].as_ptr());
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, texts[1].as_ptr());
        for extra in [error_text, update_text].into_iter().flatten() {
            texts.push(menu_text(&extra));
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, texts.last().unwrap().as_ptr());
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        let items =
            [(ID_OPEN, "Abrir el panel"), (ID_LOGS, "Ver los registros"), (ID_RESTART, "Reiniciar el servicio…")];
        for (id, label) in items {
            texts.push(menu_text(label));
            AppendMenuW(menu, MF_STRING, id, texts.last().unwrap().as_ptr());
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        texts.push(menu_text("Ocultar el icono hasta el próximo inicio de sesión"));
        AppendMenuW(menu, MF_STRING, ID_HIDE, texts.last().unwrap().as_ptr());
        SetMenuDefaultItem(menu, ID_OPEN as u32, 0); // en negrita, como el doble clic

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        // Sin esto el menú no se cierra al hacer clic fuera.
        SetForegroundWindow(hwnd);
        let cmd =
            TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, pt.x, pt.y, 0, hwnd, std::ptr::null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        cmd as usize
    };
    match cmd {
        ID_OPEN => open_panel(),
        ID_LOGS => open_logs(hwnd),
        ID_RESTART => restart_service(hwnd),
        ID_HIDE => {
            remove_icon(hwnd);
            // SAFETY: ventana propia; WM_DESTROY termina el bucle de mensajes.
            unsafe { DestroyWindow(hwnd) };
        }
        _ => {}
    }
}

fn open_panel() {
    if let Err(e) = status::open_panel() {
        message_box(&e);
    }
}

fn shell_execute(hwnd: HWND, verb: &str, file: &str, params: &str, show: i32) -> bool {
    let (v, f, p) = (wide(verb), wide(file), wide(params));
    // SAFETY: cadenas terminadas en 0 que viven hasta que vuelve la llamada.
    let r = unsafe { ShellExecuteW(hwnd, v.as_ptr(), f.as_ptr(), p.as_ptr(), std::ptr::null(), show) };
    r as isize > 32
}

fn open_logs(hwnd: HWND) {
    let logs = tpvprint::config::data_dir().join("logs");
    if !shell_execute(hwnd, "open", "explorer.exe", &format!("\"{}\"", logs.display()), SW_SHOWNORMAL) {
        message_box(&format!("No se pudo abrir {}", logs.display()));
    }
}

/// TPVPrintService.exe está en la misma carpeta. Pide permisos de administrador; si el usuario
/// cancela el aviso no pasa nada.
fn restart_service(hwnd: HWND) {
    let Some(exe) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("TPVPrintService.exe"))) else {
        return;
    };
    if shell_execute(hwnd, "runas", &exe.to_string_lossy(), "service restart", SW_HIDE) {
        balloon(hwnd, "Servicio de impresión", "Reiniciando el servicio…", false);
    }
}

/// Icono de 32 bits con transparencia a partir de los píxeles de [`render`].
unsafe fn make_icon(size: u32, status: [u8; 3]) -> HICON {
    let rgba = render(size, Some(status));
    // SAFETY: mapa de bits DIB de 32 bits del tamaño exacto en el que se copian los píxeles.
    unsafe {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32), // de arriba abajo
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(std::ptr::null_mut(), &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if color.is_null() || bits.is_null() {
            return std::ptr::null_mut();
        }
        let dst = std::slice::from_raw_parts_mut(bits.cast::<u8>(), rgba.len());
        for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(rgba.as_chunks::<4>().0) {
            *d = [s[2], s[1], s[0], s[3]]; // BGRA
        }
        // Máscara a cero: con 32 bits Windows usa el canal alfa.
        let row = size.div_ceil(16) as usize * 2;
        let zeros = vec![0u8; row * size as usize];
        let mask = CreateBitmap(size as i32, size as i32, 1, 1, zeros.as_ptr().cast());
        let info = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&info);
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}
