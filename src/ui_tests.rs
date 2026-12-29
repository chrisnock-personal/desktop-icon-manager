//! UI tests for the main screens, run headless with egui_kittest.
//!
//! The tests use sample launchers only; they never read the user's real
//! application folders. Set `DIM_SHOT_DIR` to a folder to also save a PNG of
//! each screen there (used for before/after comparisons).

use super::*;
use egui_kittest::Harness;

const WINDOW: [f32; 2] = [1100.0, 700.0];

fn sample_entry(file: &str, name: &str, icon: &str, pwa: bool, modified: bool) -> DesktopEntry {
    DesktopEntry {
        path: PathBuf::from(format!("/sample/applications/{file}.desktop")),
        name: name.into(),
        icon_value: icon.into(),
        is_chrome_pwa: pwa,
        chrome_app_id: pwa.then(|| format!("chrome-{file}-Default")),
        startup_wm_class: pwa.then(|| format!("crx_{file}")),
        modified,
        status: modified.then(|| "✔ Icon set, save to apply".to_string()),
    }
}

fn sample_entries() -> Vec<DesktopEntry> {
    vec![
        sample_entry("calendar", "Calendar", "calendar", false, false),
        sample_entry("notes", "Notes", "accessories-text-editor", false, true),
        sample_entry("chrome-mail", "Mail (PWA)", "mail-app", true, false),
        sample_entry("chrome-music", "Music (PWA)", "/sample/icons/music.png", true, true),
        sample_entry("terminal", "Terminal", "utilities-terminal", false, false),
    ]
}

fn sample_app(dark: bool) -> IconManagerApp {
    IconManagerApp {
        entries: sample_entries(),
        dark,
        palette: Palette::for_mode(dark),
        icons_dir: PathBuf::from("/sample/Pictures/Icons"),
        icons_dir_input: "/sample/Pictures/Icons".into(),
        // No real application folders: the sample entries are already loaded.
        apps_dirs: Vec::new(),
        ..Default::default()
    }
}

/// Builds a harness that draws `app` each frame with the matching theme.
fn harness(app: IconManagerApp) -> Harness<'static, IconManagerApp> {
    // The app installs its fonts in `new`, which the harness skips, so do it before the first real frame.
    let mut fonts_ready = false;
    let mut h = Harness::new_state(
        move |ctx, app: &mut IconManagerApp| {
            if !fonts_ready {
                // Fonts take effect on the next frame, so draw again after this one.
                theme::install_fonts(ctx);
                fonts_ready = true;
                ctx.request_repaint();
                return;
            }
            theme::apply(ctx, &app.palette);
            app.show(ctx);
        },
        app,
    );
    h.set_size(Vec2::new(WINDOW[0], WINDOW[1]));
    h
}

/// Saves the current frame when `DIM_SHOT_DIR` is set; otherwise does nothing.
fn save_screen(h: &mut Harness<'static, IconManagerApp>, name: &str) {
    let Ok(dir) = std::env::var("DIM_SHOT_DIR") else {
        return;
    };
    let image = h.render().expect("render screen");
    fs::create_dir_all(&dir).expect("create screenshot folder");
    image
        .save(PathBuf::from(dir).join(format!("{name}.png")))
        .expect("save screenshot");
}

#[test]
fn grid_screen_light() {
    let mut h = harness(sample_app(false));
    h.run();
    save_screen(&mut h, "grid-light");
    assert_eq!(h.state().entries.len(), 5);
}

#[test]
fn grid_screen_dark() {
    let mut h = harness(sample_app(true));
    h.run();
    save_screen(&mut h, "grid-dark");
}

#[test]
fn list_screen() {
    let mut app = sample_app(false);
    app.view = ViewMode::List;
    let mut h = harness(app);
    h.run();
    save_screen(&mut h, "list-light");
    assert!(matches!(h.state().view, ViewMode::List));
}

#[test]
fn pwa_filter_screen() {
    let mut app = sample_app(false);
    app.filter_mode = Filter::Pwa;
    let mut h = harness(app);
    h.run();
    save_screen(&mut h, "filter-pwa");
}

#[test]
fn unsaved_filter_screen() {
    let mut app = sample_app(false);
    app.filter_mode = Filter::Unsaved;
    let mut h = harness(app);
    h.run();
    save_screen(&mut h, "filter-unsaved");
}

#[test]
fn detail_panel_screen() {
    let mut app = sample_app(false);
    app.selected = Some(1);
    let mut h = harness(app);
    h.run();
    save_screen(&mut h, "detail-light");
    assert_eq!(h.state().selected, Some(1));
}

#[test]
fn detail_panel_dark_screen() {
    let mut app = sample_app(true);
    app.selected = Some(2);
    let mut h = harness(app);
    h.run();
    save_screen(&mut h, "detail-dark");
}
