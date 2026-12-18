//! Settings > Appearance > "App icon": the icon on rustyfiles' windows and managed shortcuts.

use gpui_kit::*;
use rf_win::app_icon::{WindowIcons, set_window_icon};

use crate::{settings::{self, Settings}, t};

#[derive(Default)]
struct IconState {
    current: Option<WindowIcons>,
    choice: Option<Task<()>>,
    import: Option<Task<()>>,
    revision: u64,
}

impl Global for IconState {}

/// The Choose… button: a file dialog for an icon, then [`set`].
pub fn pick(window: &mut Window, cx: &mut App) {
    let window = window.window_handle();
    let (send, receive) = futures::channel::oneshot::channel();
    let (title, files) = (t!("Simge seçin"), t!("Simge dosyaları"));
    rf_win::sta::run(move |owner| {
        let _ = send.send(rf_win::dialogs::pick(owner, title, rf_win::dialogs::Pick::File { filters: &[(files, "*.ico;*.exe;*.dll")] }));
    });
    cx.spawn(async move |cx| {
        if let Ok(Some(path)) = receive.await {
            let _ = cx.update(|cx| set(Some(path.to_string_lossy().into_owned()), Some(window), cx));
        }
    })
    .detach();
}

/// Validates a file before replacing the current choice. `None` immediately restores the program's own icon.
pub fn set(icon: Option<String>, window: Option<AnyWindowHandle>, cx: &mut App) {
    let task = resolve(icon, window, cx, |choice, cx| {
        if choice.is_some() {
            commit(choice, |_| {}, cx);
        }
    });
    cx.update_global::<IconState, _>(|state, _| state.choice = task);
}

/// Save the imported settings and the validated icon in the same snapshot. A rejected or malformed
/// choice keeps the current icon, as does a choice superseded while validation was running.
pub(crate) fn import_settings(
    icon: Option<Option<String>>, window: Option<AnyWindowHandle>, cx: &mut App,
    edit: impl FnOnce(&mut Settings) + 'static,
) {
    cx.update_global::<IconState, _>(|state, _| state.import = None);
    if let Some(icon) = icon {
        let task = resolve(icon, window, cx, move |choice, cx| commit(choice, edit, cx));
        cx.update_global::<IconState, _>(|state, _| state.import = task);
    } else {
        commit(None, edit, cx);
    }
}

enum Choice {
    Reset,
    Custom(String, WindowIcons),
}

fn resolve(
    icon: Option<String>, window: Option<AnyWindowHandle>, cx: &mut App,
    finish: impl FnOnce(Option<Choice>, &mut App) + 'static,
) -> Option<Task<()>> {
    // Dropping a standalone choice cancels its load. An import still applies its other settings
    // if the user picks a newer icon while its old icon is being validated.
    let revision = cx.update_global::<IconState, _>(|state, _| {
        state.choice = None;
        state.revision += 1;
        state.revision
    });
    let Some(path) = icon else {
        let choice = cx.global::<Settings>().app_icon.is_some().then_some(Choice::Reset);
        finish(choice, cx);
        return None;
    };
    let path = path.trim().to_owned();
    Some(cx.spawn(async move |cx| {
        let source = path.clone();
        let icons = cx.background_executor().spawn(async move { WindowIcons::load(&source) }).await;
        let _ = cx.update(|cx| {
            if cx.global::<IconState>().revision != revision {
                finish(None, cx);
            } else if let Some(icons) = icons {
                finish(Some(Choice::Custom(path, icons)), cx);
            } else {
                log::warn!("app icon: no icon in {path}");
                if let Some(window) = window.filter(|w| cx.windows().contains(w)).or_else(|| cx.active_window()) {
                    let _ = window.update(cx, |_, window, cx| {
                        crate::prompt::notice(t!("Uygulama simgesi"), t!("Dosya okunamadı: {path}").replace("{path}", &path), window, cx);
                    });
                }
                finish(None, cx);
            }
        });
    }))
}

fn commit(choice: Option<Choice>, edit: impl FnOnce(&mut Settings), cx: &mut App) {
    let icon = choice.map(|choice| match choice {
        Choice::Reset => (None, None),
        Choice::Custom(path, icons) => (Some(path), Some(icons)),
    });
    settings::update(cx, |s| {
        edit(s);
        if let Some((path, _)) = &icon {
            s.app_icon_reset = path.is_none();
            s.app_icon = path.clone();
        }
    });
    if let Some((path, icons)) = icon {
        update_windows(icons, cx);
        write(path);
    }
}

/// Restores managed shortcuts and loads the saved window icon, including after an update.
pub fn init(file_manager: bool, cx: &mut App) {
    cx.set_global(IconState::default());
    if !file_manager {
        return;
    }
    match cx.global::<Settings>().shortcut_icon() {
        Some(Some(path)) => {
            let path = path.to_owned();
            cx.spawn(async move |cx| {
                let source = path.clone();
                let icons = cx.background_executor().spawn(async move { WindowIcons::load(&source) }).await;
                if let Some(icons) = icons {
                    let _ = cx.update(|cx| {
                        if cx.global::<Settings>().app_icon.as_deref() == Some(path.as_str()) && cx.global::<IconState>().current.is_none() {
                            update_windows(Some(icons), cx);
                            write(Some(path));
                        }
                    });
                }
            })
            .detach();
        }
        Some(None) => write(None),
        None => {}
    }
}

/// New taskbar windows use the same icon as the ones that are already open.
pub fn apply_to_window(window: &Window, cx: &App) {
    if let Some(icon) = cx.try_global::<IconState>().and_then(|state| state.current.as_ref()) {
        set_window_icon(crate::look::window::hwnd_of(window), Some(icon));
    }
}

fn update_windows(icons: Option<WindowIcons>, cx: &mut App) {
    cx.update_global::<IconState, _>(|state, _| {
        // Windows borrows the handles. Replace them on open windows before releasing the old pair.
        rf_win::app_icon::update_thread_windows(icons.as_ref());
        state.current = icons;
    });
}

fn write(icon: Option<String>) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LATEST: AtomicU64 = AtomicU64::new(0);
    static WRITE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let request = LATEST.fetch_add(1, Ordering::Relaxed) + 1;
    std::thread::spawn(move || {
        let _write = WRITE.lock();
        if request != LATEST.load(Ordering::Relaxed) {
            return;
        }
        rf_win::shell::ensure_com();
        let n = rf_win::app_icon::apply(icon.as_deref());
        if n > 0 {
            log::info!("app icon: {n} shortcut(s) changed");
        }
        // the running windows too (#2386: a taskbar button that is not combined shows the window's own icon)
        let w = rf_win::app_icon::apply_to_windows(icon.as_deref());
        log::info!("app icon: {w} window(s) got it");
    });
}
