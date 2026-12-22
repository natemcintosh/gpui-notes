#![allow(clippy::unreadable_literal)]
// Release builds on Windows are GUI-subsystem apps, so launching one doesn't
// also open a console window. Debug builds keep the console for logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use gpui::{actions, px, size, App, AppContext, Bounds, KeyBinding, WindowBounds, WindowOptions};
use gpui_notes::autocorrect::{self, Autocorrect};
use gpui_notes::block_view;
use gpui_notes::cmd;
use gpui_notes::config;
use gpui_notes::errors::{self, LastError};
use gpui_notes::goto_word;
use gpui_notes::history::NavHistory;
use gpui_notes::journal;
use gpui_notes::outline_view;
use gpui_notes::page_links::LinkIndex;
use gpui_notes::page_picker;
use gpui_notes::registry::{save_all_on_quit, CurrentPage, PageRegistry};
use gpui_notes::root_view::{self, RootView};
use gpui_notes::search;
use gpui_notes::source::source_label;
use gpui_notes::spellcheck::{self, SpellChecker};
use gpui_notes::store::NotesStore;
use gpui_notes::text_input;
use gpui_notes::theme;
use gpui_notes::window_frame::WindowFrame;
use gpui_platform::application;

actions!(gpui_notes, [Quit, Hide, HideOtherApps]);

/// Sets the Dock icon. macOS reads an app's icon from its `.app` bundle, but
/// `cargo install` and `cargo binstall` install a bare binary.
#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let mtm = MainThreadMarker::new().expect("gpui runs the app on the main thread");
    let data = NSData::with_bytes(include_bytes!("../assets/gpui-notes.png"));
    if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
        // SAFETY: the image is non-nil, so it's a valid application icon.
        unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image)) };
    }
}

/// Sets the editor's per-machine globals: the spell checker with the
/// personal dictionary, and the auto-correct rules. Unreadable files are
/// reported, and the app starts without them.
fn load_editor_settings(cx: &mut App) {
    let mut spell_checker = SpellChecker::new(spellcheck::personal_dictionary_path());
    if let Err(e) = spell_checker.load_personal_words() {
        errors::report(format!("couldn't read the personal dictionary: {e}"), cx);
    }
    cx.set_global(spell_checker);
    let mut autocorrect = Autocorrect::new(config::active_config_path());
    if let Err(e) = autocorrect.load() {
        errors::report(format!("couldn't read the auto-correct rules: {e}"), cx);
    }
    cx.set_global(autocorrect);
}

fn main() {
    application().run(|cx: &mut App| {
        #[cfg(target_os = "macos")]
        set_dock_icon();
        text_input::bind_keys(cx);
        block_view::bind_keys(cx);
        outline_view::bind_keys(cx);
        page_picker::bind_keys(cx);
        search::bind_keys(cx);
        goto_word::bind_keys(cx);
        autocorrect::bind_keys(cx);
        root_view::bind_keys(cx);
        cx.bind_keys([KeyBinding::new(cmd!("q"), Quit, None)]);
        // macOS apps conventionally hide with cmd-h (and hide everything
        // else with cmd-alt-h); there is no such convention on Linux, where
        // ctrl-h is just a key.
        #[cfg(target_os = "macos")]
        cx.bind_keys([
            KeyBinding::new("cmd-h", Hide, None),
            KeyBinding::new("cmd-alt-h", HideOtherApps, None),
        ]);
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        cx.on_action(|_: &Hide, cx: &mut App| cx.hide());
        cx.on_action(|_: &HideOtherApps, cx: &mut App| cx.hide_other_apps());
        // Without a menu bar of its own, macOS keeps showing the previously
        // active app's menus. The bold app-menu title comes from the bundle
        // (or, run unbundled, the executable name), not from this `Menu`'s name.
        #[cfg(target_os = "macos")]
        cx.set_menus([
            gpui::Menu::new("GPUI Notes").items([
                gpui::MenuItem::action("Auto-correct…", root_view::OpenAutocorrect),
                gpui::MenuItem::separator(),
                gpui::MenuItem::os_submenu("Services", gpui::SystemMenuType::Services),
                gpui::MenuItem::separator(),
                gpui::MenuItem::action("Hide GPUI Notes", Hide),
                gpui::MenuItem::action("Hide Others", HideOtherApps),
                gpui::MenuItem::separator(),
                gpui::MenuItem::action("Quit GPUI Notes", Quit),
            ]),
            gpui::Menu::new("View").items([gpui::MenuItem::action(
                "Toggle Light/Dark Theme",
                root_view::ToggleTheme,
            )]),
        ]);

        let root_dir = NotesStore::default_root().expect("resolve notes root");
        let store = NotesStore::new(root_dir).expect("init notes store");
        let (link_index, skipped) = LinkIndex::rebuild_from(&store).expect("index page links");
        cx.set_global(link_index);
        cx.set_global(PageRegistry::new(store));
        cx.set_global(CurrentPage::default());
        cx.set_global(LastError::default());
        if !skipped.is_empty() {
            let files: Vec<String> = skipped
                .iter()
                .map(|(source, err)| format!("{} ({err})", source_label(source)))
                .collect();
            errors::report(
                format!("skipped unreadable notes: {}", files.join(", ")),
                cx,
            );
        }
        load_editor_settings(cx);
        cx.set_global(NavHistory::default());
        save_all_on_quit(cx);
        // Deliberately not `navigate_to`: the first page is not a history
        // entry, so the back stack starts empty.
        journal::open_journals(cx).expect("open journals");

        theme::set(cx.window_appearance().into(), cx);
        let bounds = Bounds::centered(None, size(px(640.0), px(420.0)), cx);
        let opening = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                // Matches the desktop entry name, so GNOME shows its icon.
                app_id: Some("gpui-notes".into()),
                ..Default::default()
            },
            |window, cx| {
                // Follow the desktop's light/dark switch, overriding a manual
                // toggle. gpui also fires this for unrelated window-control
                // changes, so act only when the appearance really changed.
                let mut last = window.appearance();
                window
                    .observe_window_appearance(move |window, cx| {
                        let appearance = window.appearance();
                        if appearance != last {
                            last = appearance;
                            theme::set(appearance.into(), cx);
                        }
                    })
                    .detach();
                let root = cx.new(RootView::new);
                root.update(cx, |_, cx| RootView::refresh_on_activation(window, cx));
                root.update(cx, |view, cx| view.park_focus(window, cx));
                cx.activate(true);
                cx.new(|_| WindowFrame::new("GPUI Notes", root))
            },
        );
        // Dropping the task would cancel the window. There is no logger, so
        // panic rather than `detach_and_log_err`, which would leave a
        // windowless process behind.
        cx.spawn(async move |_| opening.await.expect("open main window"))
            .detach();
    });
}
