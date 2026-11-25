//! The WebView2 behind Cambridge verification (`verify.rs` has the rules). One thread of
//! its own, with its own window and message loop, started only when a lookup was stopped
//! and ended once idle, so the card's thread never waits on it.
use crate::verify::{self, Effect, Event, Phase};
use std::cell::RefCell;
use std::sync::Mutex;
use std::time::Duration;
use webview2_com::{
    BrowserProcessExitedEventHandler, CoreWebView2EnvironmentOptions,
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    ExecuteScriptCompletedHandler, Microsoft::Web::WebView2::Win32::*,
    NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, ProcessFailedEventHandler, WebMessageReceivedEventHandler,
};
use windows::{
    core::*,
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{Com::*, LibraryLoader::GetModuleHandleW},
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
};

/// Posted to the browser's window when there are commands or fetches for it.
pub const WM_WAKE: u32 = WM_APP + 1;
const HOME: &str = "https://dictionary.cambridge.org/";
/// The small same-origin page the fetches run from: plain text, no scripts, no ads.
/// About 90 MB for the whole WebView2, against 430+ MB on the home page.
const LIGHT: &str = "https://dictionary.cambridge.org/robots.txt";
/// Reads the page on screen: through means a finished Cambridge page with its own search
/// box and no check on it (an error page or a page between navigations is not through).
const PROBE: &str = r#"(() => { const t = document.title; const check = !!document.querySelector('#challenge-form, #cf-chl-widget, #challenge-running, script[src*="challenge-platform"]') || /just a moment|请稍候/i.test(t); const site = location.origin === 'https://dictionary.cambridge.org'; const own = !!document.querySelector('#searchword, form[action*="search"]'); return site && !check && own && document.readyState === 'complete' ? 'PASSED' : 'WAIT'; })()"#;
const PROBE_TIMER: usize = 1;
const IDLE_TIMER: usize = 2;
/// How long a closing browser may take to exit before the thread ends anyway.
const EXIT_TIMER: usize = 3;
const EXIT_WAIT: Duration = Duration::from_secs(10);
/// Closed this long after the last fetch; the pass stays in the data folder.
const IDLE: Duration = Duration::from_secs(180);
/// Low-memory switches for the out-of-sight browser. The visible one keeps the defaults:
/// that is the setup the person's pass was measured with.
const QUIET: &str = "--disable-gpu --disable-software-rasterizer";

static THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

struct Browser {
    hwnd: HWND,
    /// Kept to hear the browser process exit when closing.
    environment: Option<ICoreWebView2Environment>,
    closing: bool,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    /// The navigation to `LIGHT`, whose end says whether the pass holds.
    light: Option<u64>,
}

thread_local! {
    static BROWSER: RefCell<Option<Browser>> = const { RefCell::new(None) };
}

/// The WebView2 runtime is there (Windows 11 ships it; Windows 10 usually has it).
pub fn installed() -> bool {
    let mut version = PWSTR::null();
    let found =
        unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) }
            .is_ok()
            && !version.is_null();
    if !version.is_null() {
        unsafe { CoTaskMemFree(Some(version.0 as *const _)) };
    }
    found
}

/// Starts the browser's thread, after the previous one (if any) has fully ended.
pub fn spawn(visible: bool, scripts: bool) {
    let mut thread = THREAD.lock().unwrap_or_else(|p| p.into_inner());
    let previous = thread.take();
    *thread = Some(std::thread::spawn(move || {
        if let Some(previous) = previous {
            let _ = previous.join();
        }
        let mut hwnd = 0;
        if run(visible, scripts, &mut hwnd).is_err() {
            verify::dispatch(Event::Crashed);
        }
        verify::gone(hwnd);
    }));
}

fn run(visible: bool, scripts: bool, registered: &mut isize) -> Result<()> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let hwnd = window()?;
    *registered = hwnd.0 as isize;
    BROWSER.with(|b| {
        *b.borrow_mut() = Some(Browser {
            hwnd,
            environment: None,
            closing: false,
            controller: None,
            webview: None,
            light: None,
        })
    });
    verify::register(hwnd.0 as isize);
    if visible {
        show(hwnd);
    }
    let folder = verify::data_folder()
        .ok_or_else(|| Error::from(E_FAIL))?
        .join("WebView2");
    let options = CoreWebView2EnvironmentOptions::default();
    if !visible {
        unsafe { options.set_additional_browser_arguments(QUIET.to_owned()) };
    }
    let options: ICoreWebView2EnvironmentOptions = options.into();
    environment(folder, options, hwnd, scripts, 0);
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    // Released outside the borrow, like every other WebView2 call here.
    let browser = BROWSER.with(|b| b.borrow_mut().take());
    drop(browser);
    unsafe { CoUninitialize() };
    Ok(())
}

/// A browser that just closed on the same data folder may hold it for a moment: a new
/// environment may still be handed the old browser, whose controller then fails with
/// ERROR_INVALID_STATE. Either step failing starts over, for up to about 5 s.
fn environment(
    folder: std::path::PathBuf,
    options: ICoreWebView2EnvironmentOptions,
    hwnd: HWND,
    scripts: bool,
    attempt: u32,
) {
    let (again_folder, again_options) = (folder.clone(), options.clone());
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |result, environment| {
            #[cfg(debug_assertions)]
            eprintln!("verify: environment attempt {attempt}: {result:?}");
            let again: Box<dyn FnOnce()> = Box::new(move || {
                std::thread::sleep(Duration::from_millis(250));
                self::environment(again_folder, again_options, hwnd, scripts, attempt + 1);
            });
            match (result, environment) {
                (Ok(()), Some(environment)) => {
                    controller(environment, hwnd, scripts, (attempt < 20).then_some(again))
                }
                _ if attempt < 20 => again(),
                _ => crash(),
            }
            Ok(())
        },
    ));
    let started = unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            &HSTRING::from(folder.as_os_str()),
            &options,
            &handler,
        )
    };
    if let Err(error) = started {
        #[cfg(debug_assertions)]
        eprintln!("verify: environment call {attempt}: {error:?}");
        let _ = error;
        crash();
    }
}

fn crash() {
    #[cfg(debug_assertions)]
    eprintln!("verify: crash in {:?}", verify::phase());
    verify::dispatch(Event::Crashed);
    // `Close` may already be queued; make sure the loop ends either way.
    if let Some((hwnd, _)) = parts() {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

fn controller(
    environment: ICoreWebView2Environment,
    hwnd: HWND,
    scripts: bool,
    again: Option<Box<dyn FnOnce()>>,
) {
    let kept = environment.clone();
    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |result, controller| {
            #[cfg(debug_assertions)]
            eprintln!("verify: controller {result:?}");
            match (result, controller) {
                (Ok(()), Some(controller)) => {
                    BROWSER.with(|b| {
                        if let Some(b) = b.borrow_mut().as_mut() {
                            b.environment = Some(kept.clone());
                        }
                    });
                    if let Err(error) = ready(controller, hwnd, scripts) {
                        #[cfg(debug_assertions)]
                        eprintln!("verify: ready {error:?}");
                        let _ = error;
                        crash();
                    }
                }
                _ => match again {
                    Some(again) => again(),
                    None => crash(),
                },
            }
            Ok(())
        },
    ));
    if unsafe { environment.CreateCoreWebView2Controller(hwnd, &handler) }.is_err() {
        crash();
    }
}

fn ready(controller: ICoreWebView2Controller, hwnd: HWND, scripts: bool) -> Result<()> {
    let webview = unsafe { controller.CoreWebView2()? };
    unsafe {
        let settings = webview.Settings()?;
        settings.SetIsScriptEnabled(scripts)?;
        settings.SetIsWebMessageEnabled(true)?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetAreDefaultContextMenusEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        settings.SetAreHostObjectsAllowed(false)?;
        settings.SetIsZoomControlEnabled(false)?;
        let mut token = 0i64;
        webview.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    let mut uri = PWSTR::null();
                    let mut id = 0u64;
                    args.Uri(&mut uri)?;
                    args.NavigationId(&mut id)?;
                    let uri = webview2_com::take_pwstr(uri);
                    if uri == LIGHT {
                        BROWSER.with(|b| {
                            if let Some(b) = b.borrow_mut().as_mut() {
                                b.light = Some(id);
                            }
                        });
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        webview.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(|_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut id = 0u64;
                args.NavigationId(&mut id)?;
                let light = BROWSER.with(|b| b.borrow().as_ref().and_then(|b| b.light));
                if light != Some(id) {
                    return Ok(());
                }
                let mut ok = BOOL::default();
                let mut status = 0i32;
                args.IsSuccess(&mut ok)?;
                if let Ok(args) = args.cast::<ICoreWebView2NavigationCompletedEventArgs2>() {
                    let _ = args.HttpStatusCode(&mut status);
                }
                // A page that failed to load at all counts as 0, whatever its status said.
                let status = if ok.as_bool() || status != 0 {
                    status
                } else {
                    0
                };
                verify::dispatch(Event::Loaded(u16::try_from(status).unwrap_or(0)));
                Ok(())
            })),
            &mut token,
        )?;
        webview.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    let mut text = PWSTR::null();
                    if args.TryGetWebMessageAsString(&mut text).is_ok() {
                        verify::deliver(&webview2_com::take_pwstr(text));
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        // Links that would open a window go nowhere.
        webview.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetHandled(true)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        webview.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(|_, _| {
                #[cfg(debug_assertions)]
                eprintln!("verify: process failed");
                crash();
                Ok(())
            })),
            &mut token,
        )?;
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        controller.SetBounds(rect)?;
        controller.SetIsVisible(true)?;
    }
    BROWSER.with(|b| {
        if let Some(b) = b.borrow_mut().as_mut() {
            b.controller = Some(controller);
            b.webview = Some(webview);
        }
    });
    work();
    Ok(())
}

/// The window and the page, copied out of `BROWSER`: no borrow may be held while calling
/// WebView2 or Windows, which can call straight back into this thread's handlers (they
/// borrow it too, and a double borrow panics, which aborts the whole app).
fn parts() -> Option<(HWND, Option<ICoreWebView2>)> {
    BROWSER.with(|b| b.borrow().as_ref().map(|b| (b.hwnd, b.webview.clone())))
}

/// Carries out the queued commands, then sends the queued fetches.
fn work() {
    let Some((hwnd, Some(webview))) = parts() else {
        // Not ready yet: everything waits, except a close.
        if verify::phase() == Phase::Closed {
            quit();
        }
        return;
    };
    let (commands, scripts) = verify::take_work();
    for command in commands {
        if command == Effect::Close {
            quit();
            return;
        }
        let _ = command_on(hwnd, &webview, command);
    }
    for script in &scripts {
        let ignore = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
        unsafe {
            let _ = webview.ExecuteScript(&HSTRING::from(script), &ignore);
            SetTimer(Some(hwnd), IDLE_TIMER, IDLE.as_millis() as u32, None);
        }
    }
}

fn command_on(hwnd: HWND, webview: &ICoreWebView2, command: Effect) -> Result<()> {
    unsafe {
        match command {
            Effect::Home => {
                webview.Settings()?.SetIsScriptEnabled(true)?;
                webview.Navigate(&HSTRING::from(HOME))?;
                SetTimer(Some(hwnd), PROBE_TIMER, 1000, None);
            }
            Effect::Light => {
                let _ = KillTimer(Some(hwnd), PROBE_TIMER);
                // Takes effect with the next navigation, which is this one.
                webview.Settings()?.SetIsScriptEnabled(false)?;
                webview.Navigate(&HSTRING::from(LIGHT))?;
                SetTimer(Some(hwnd), IDLE_TIMER, IDLE.as_millis() as u32, None);
            }
            Effect::Show => show(hwnd),
            Effect::Hide => {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            _ => {}
        }
    }
    Ok(())
}

/// On top, like the card (which may be pinned there), so the check is never hidden
/// behind it.
fn show(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Closes the browser, then ends the thread once its process has exited (or after
/// `EXIT_WAIT`). The next browser on the same data folder starts only after that: one
/// started while the old process is still shutting down attaches to it and cannot make
/// a controller (ERROR_INVALID_STATE), and keeps it from exiting.
fn quit() {
    let taken = BROWSER.with(|b| {
        b.borrow_mut().as_mut().and_then(|b| {
            if b.closing {
                return None;
            }
            b.closing = true;
            b.webview = None;
            Some((b.hwnd, b.controller.take(), b.environment.clone()))
        })
    });
    let Some((hwnd, controller, environment)) = taken else {
        // Nothing was ever made, or already closing.
        if BROWSER.with(|b| {
            b.borrow()
                .as_ref()
                .is_none_or(|b| b.controller.is_none() && !b.closing)
        }) {
            finish();
        }
        return;
    };
    unsafe {
        let _ = KillTimer(Some(hwnd), PROBE_TIMER);
        let _ = KillTimer(Some(hwnd), IDLE_TIMER);
        let _ = ShowWindow(hwnd, SW_HIDE);
        let waiting = controller.is_some()
            && environment
                .and_then(|e| e.cast::<ICoreWebView2Environment5>().ok())
                .is_some_and(|e| {
                    let mut token = 0i64;
                    e.add_BrowserProcessExited(
                        &BrowserProcessExitedEventHandler::create(Box::new(|_, _| {
                            finish();
                            Ok(())
                        })),
                        &mut token,
                    )
                    .is_ok()
                });
        if let Some(controller) = controller {
            let _ = controller.Close();
        }
        if waiting {
            SetTimer(Some(hwnd), EXIT_TIMER, EXIT_WAIT.as_millis() as u32, None);
        } else {
            finish();
        }
    }
}

/// The browser is gone (or never came): destroy the window and end the thread's loop.
fn finish() {
    let taken = BROWSER.with(|b| {
        b.borrow_mut().as_mut().map(|b| {
            b.environment = None;
            b.hwnd
        })
    });
    if let Some(hwnd) = taken {
        unsafe {
            let _ = KillTimer(Some(hwnd), EXIT_TIMER);
            let _ = DestroyWindow(hwnd);
        }
    }
    unsafe { PostQuitMessage(0) };
}

fn probe() {
    BROWSER.with(|b| {
        let webview = b.borrow().as_ref().and_then(|b| b.webview.clone());
        let Some(webview) = webview else {
            return;
        };
        let handler = ExecuteScriptCompletedHandler::create(Box::new(|result, value| {
            if result.is_ok() && verify::phase() == Phase::Checking {
                verify::dispatch(Event::Probe(value == "\"PASSED\""));
            }
            Ok(())
        }));
        unsafe {
            let _ = webview.ExecuteScript(&HSTRING::from(PROBE), &handler);
        }
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_WAKE => {
            work();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == PROBE_TIMER => {
            probe();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == EXIT_TIMER => {
            finish();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == IDLE_TIMER => {
            if !verify::busy() {
                let _ = KillTimer(Some(hwnd), IDLE_TIMER);
                verify::dispatch(Event::Idle);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            let controller =
                BROWSER.with(|b| b.borrow().as_ref().and_then(|b| b.controller.clone()));
            if let Some(controller) = controller {
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                let _ = controller.SetBounds(rect);
            }
            LRESULT(0)
        }
        // The person closing the window ends the attempt; the rules decide what that means.
        WM_CLOSE => {
            verify::dispatch(Event::WindowClosed);
            if verify::phase() != Phase::Checking {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// A plain window titled with the site's address, 640 × 560 at 100 %, in the middle of
/// the screen the pointer is on. Hidden until the rules show it.
fn window() -> Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("WordSideVerify");
        // The exe's own icon (resource 1, see assets/wordside.rc); none if it wasn't built in.
        #[allow(clippy::manual_dangling_ptr)] // MAKEINTRESOURCE(1): an id, not a pointer.
        let icon = LoadIconW(Some(instance.into()), PCWSTR(1 as *const u16)).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: icon,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("dictionary.cambridge.org — WordSide"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            640,
            560,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let area = info.rcWork;
        let scale = GetDpiForWindow(hwnd).max(96) as i32;
        let (w, h) = (640 * scale / 96, 560 * scale / 96);
        let _ = SetWindowPos(
            hwnd,
            None,
            area.left + (area.right - area.left - w) / 2,
            area.top + (area.bottom - area.top - h) / 2,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        Ok(hwnd)
    }
}
