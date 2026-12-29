use eframe::egui;
use egui::text::LayoutJob;
use egui::{
    Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, RichText, ScrollArea,
    Sense, Stroke, Vec2,
};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

mod icon_data;
mod icons;
mod install;
mod theme;

use theme::Palette;

// ──────────────────────────────────────────────────────────────────────────────
// Data structures
// ──────────────────────────────────────────────────────────────────────────────

/// Where a save ended up: in place, or in a local copy that shadows a
/// read-only system entry.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SaveLocation {
    Original,
    LocalCopy(PathBuf),
}

#[derive(Debug, Clone)]
struct DesktopEntry {
    /// Absolute path to the .desktop file
    path: PathBuf,
    /// Human-readable application name (Name= field)
    name: String,
    /// Current value of Icon= field (may be a path or a named icon)
    icon_value: String,
    /// Whether this is a Chrome PWA
    is_chrome_pwa: bool,
    /// For Chrome PWAs: the app-id slug  (e.g. "chrome-<id>-Default")
    chrome_app_id: Option<String>,
    /// Current StartupWMClass= value (Chrome PWA only)
    startup_wm_class: Option<String>,
    /// Dirty flag -true if any field was modified but not yet saved
    modified: bool,
    /// Status message shown in the row
    status: Option<String>,
}

impl DesktopEntry {
    /// Parse a single .desktop file.
    fn load(path: PathBuf) -> Option<Self> {
        let content = fs::read_to_string(&path).ok()?;
        let mut name = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let mut icon_value = String::new();
        let mut startup_wm_class: Option<String> = None;
        let mut in_desktop_section = false;

        for line in content.lines() {
            let line = line.trim();
            if line == "[Desktop Entry]" {
                in_desktop_section = true;
                continue;
            }
            if line.starts_with('[') {
                in_desktop_section = false;
                continue;
            }
            if !in_desktop_section {
                continue;
            }
            match key_value(line) {
                Some(("Name", v)) => name = v.to_string(),
                Some(("Icon", v)) => icon_value = v.to_string(),
                Some(("StartupWMClass", v)) => startup_wm_class = Some(v.to_string()),
                _ => {}
            }
        }

        // Detect Chrome PWA pattern:
        // File name like: com.google.Chrome.flextop.chrome-<appid>-Default.desktop
        let filename = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        let (is_chrome_pwa, chrome_app_id) = detect_chrome_pwa(&filename, &icon_value);

        Some(DesktopEntry {
            path,
            name,
            icon_value,
            is_chrome_pwa,
            chrome_app_id,
            startup_wm_class,
            modified: false,
            status: None,
        })
    }

    /// Write changes back to the .desktop file.
    fn save(&mut self) -> Result<SaveLocation, String> {
        self.save_to_home(&dirs_next())
    }

    /// The save implementation, with the home directory passed in so tests
    /// can exercise the read-only-system-entry fallback in a temp folder.
    fn save_to_home(&mut self, home: &Path) -> Result<SaveLocation, String> {
        let content =
            fs::read_to_string(&self.path).map_err(|e| format!("Read error: {e}"))?;

        let mut new_lines: Vec<String> = Vec::new();
        let mut in_desktop_section = false;
        let mut icon_written = false;
        let mut wm_written = false;

        for line in content.lines() {
            let trimmed = line.trim();

            if trimmed == "[Desktop Entry]" {
                in_desktop_section = true;
                new_lines.push(line.to_string());
                continue;
            }
            if trimmed.starts_with('[') && trimmed != "[Desktop Entry]" {
                // Before leaving the section, flush any missing keys
                if in_desktop_section {
                    if !icon_written {
                        new_lines.push(format!("Icon={}", self.icon_value));
                    }
                    if self.is_chrome_pwa && !wm_written {
                        if let Some(wm) = self.wm_class_to_write() {
                            new_lines.push(format!("StartupWMClass={wm}"));
                        }
                    }
                }
                in_desktop_section = false;
                new_lines.push(line.to_string());
                continue;
            }

            if in_desktop_section {
                match key_value(trimmed).map(|(k, _)| k) {
                    // Only the first occurrence is rewritten; a duplicate
                    // key is dropped rather than left with the old value.
                    Some("Icon") => {
                        if !icon_written {
                            new_lines.push(format!("Icon={}", self.icon_value));
                            icon_written = true;
                        }
                        continue;
                    }
                    Some("StartupWMClass") if self.is_chrome_pwa => {
                        match &self.startup_wm_class {
                            // Untouched: keep the line as it was.
                            None => new_lines.push(line.to_string()),
                            // Cleared in the editor: remove the key.
                            Some(wm) if wm.is_empty() => {}
                            Some(wm) => {
                                if !wm_written {
                                    new_lines.push(format!("StartupWMClass={wm}"));
                                }
                            }
                        }
                        wm_written = true;
                        continue;
                    }
                    _ => {}
                }
            }

            new_lines.push(line.to_string());
        }

        // Handle case where [Desktop Entry] is the last section
        if in_desktop_section {
            if !icon_written {
                new_lines.push(format!("Icon={}", self.icon_value));
            }
            if self.is_chrome_pwa && !wm_written {
                if let Some(wm) = self.wm_class_to_write() {
                    new_lines.push(format!("StartupWMClass={wm}"));
                }
            }
        }

        let new_content = new_lines.join("\n") + "\n";
        let denied = match write_atomic(&self.path, &new_content) {
            Ok(()) => {
                self.modified = false;
                self.status = Some("✔ Saved".to_string());
                return Ok(SaveLocation::Original);
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => e,
            Err(e) => return Err(format!("Write error: {e}")),
        };

        // GH #16: a launcher in the user's own applications folder can be a
        // symlink to a file the user can't write, such as a system launcher.
        // Writing through the link then fails, and no shadow copy can help
        // because the link already is the local file. Fall back to the old
        // behaviour: a plain local copy written over the link, which then
        // shadows its target.
        let local_dir = home.join(".local/share/applications");
        if self.path.parent() == Some(local_dir.as_path())
            && fs::symlink_metadata(&self.path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
        {
            write_atomic_replacing_link(&self.path, &new_content).map_err(|e| {
                format!("Write error: {denied}; local copy over the link also failed: {e}")
            })?;
            self.modified = false;
            self.status = Some("✔ Saved a local copy over the link".to_string());
            return Ok(SaveLocation::LocalCopy(self.path.clone()));
        }

        // A root-owned /usr/share/applications entry can't be written, but a
        // file of the same name in ~/.local/share/applications shadows it.
        let local = local_application_path(home, &self.path)
            .ok_or_else(|| format!("Write error: {denied}"))?;
        if let Some(parent) = local.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Write error: {denied}; could not create {}: {e}", parent.display()))?;
        }
        write_atomic(&local, &new_content).map_err(|e| {
            format!("Write error: {denied}; local copy at {} also failed: {e}", local.display())
        })?;

        self.path = local.clone();
        self.modified = false;
        self.status = Some(format!("✔ Saved to {}", local.display()));
        Ok(SaveLocation::LocalCopy(local))
    }

    /// The StartupWMClass to add when the file has none: never an empty one.
    fn wm_class_to_write(&self) -> Option<&str> {
        self.startup_wm_class.as_deref().filter(|s| !s.is_empty())
    }
}

/// Split a `Key=Value` line. The spec allows spaces around `=`; localised
/// keys (`Name[de]=`) keep their brackets, so they never match a plain key.
fn key_value(line: &str) -> Option<(&str, &str)> {
    let (k, v) = line.split_once('=')?;
    Some((k.trim(), v.trim_start()))
}

/// Reapply unsaved changes to an entry freshly loaded from disk. Refresh
/// re-scans the folders, but it must not silently act as Discard: an icon
/// that was just installed is in the theme even though `Icon=` isn't saved.
fn carry_over_edits(mut fresh: DesktopEntry, previous: &[DesktopEntry]) -> DesktopEntry {
    if let Some(old) = previous.iter().find(|e| e.path == fresh.path && e.modified) {
        fresh.icon_value = old.icon_value.clone();
        fresh.startup_wm_class = old.startup_wm_class.clone();
        fresh.modified = true;
        fresh.status = old.status.clone();
    }
    fresh
}

/// Mark `key` as most recently used and return the key pushed out of the
/// bounded texture cache, if any.
fn touch_texture_order(order: &mut VecDeque<String>, key: &str) -> Option<String> {
    order.retain(|k| k != key);
    order.push_back(key.to_string());
    if order.len() > MAX_ICON_TEXTURES {
        order.pop_front()
    } else {
        None
    }
}

/// The theme name an `Icon=` value refers to: the value itself for a bare
/// name (which may contain dots, like `org.gnome.Foo`), or the file stem for
/// a path to a file.
fn own_icon_name(icon_value: &str) -> Option<&str> {
    if icon_value.is_empty() {
        None
    } else if icon_value.contains('/') {
        Path::new(icon_value).file_stem().and_then(|s| s.to_str())
    } else {
        Some(icon_value)
    }
}

/// The user-level launcher that shadows `path`, if `path` isn't already there.
fn local_application_path(home: &Path, path: &Path) -> Option<PathBuf> {
    let dir = home.join(".local/share/applications");
    if path.parent() == Some(dir.as_path()) {
        return None;
    }
    Some(dir.join(path.file_name()?))
}

/// Write a file by creating a temporary file beside it and renaming it over
/// the original. A crash or a full disk can then leave either the old file or
/// the new one, never a truncated launcher that disappears from the menu.
///
/// The original's permissions are copied to the temporary file: Chrome's PWA
/// launchers are executable, and `fs::write` on a new file would drop that.
fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    write_atomic_with_symlinks(path, content, true)
}

/// `write_atomic` without the symlink resolution: when `path` is a
/// symlink the rename replaces the link itself with the written file,
/// which is the pre-#14 behaviour `save_to_home` falls back to when the
/// link's target can't be written.
fn write_atomic_replacing_link(path: &Path, content: &str) -> io::Result<()> {
    write_atomic_with_symlinks(path, content, false)
}

fn write_atomic_with_symlinks(path: &Path, content: &str, follow_symlinks: bool) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    // GH #14: many setups keep launchers as symlinks into a dotfiles repo
    // (GNU stow and friends). rename() over the link would replace the link
    // with a plain file, so the edit would never reach the real file and the
    // dotfiles copy would quietly drift. Resolve the link and write
    // atomically next to the real file instead; the link itself is kept. A
    // dangling link fails here with its target's path in the message, and a
    // read-only target surfaces the usual PermissionDenied handling.
    let resolved;
    let path: &Path = if follow_symlinks {
        match fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_symlink() => {
                resolved = fs::canonicalize(path)?;
                resolved.as_path()
            }
            _ => path,
        }
    } else {
        path
    };
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path has no parent directory")
    })?;
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path has no file name")
    })?;
    let permissions = fs::metadata(path).ok().map(|m| m.permissions());

    for offset in 0..100 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(offset);
        let tmp = dir.join(format!(".{}.tmp-{}-{}", name.to_string_lossy(), std::process::id(), seq));
        let mut file = match fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };

        let result = (|| {
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            if let Some(permissions) = permissions {
                fs::set_permissions(&tmp, permissions)?;
            }
            drop(file);
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        return result;
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a temporary file beside the launcher",
    ))
}

/// Find a complete `chrome-<appid>-<profile>` slug in `text`, where the
/// profile is `Default` or `Profile_<n>` (Chrome's "Profile 1" folder, and so
/// on, for apps installed in a second profile). App IDs are alphanumeric: a
/// non-empty ID plus the profile suffix distinguishes a PWA from names like
/// `google-chrome` or `chrome--Default`.
fn chrome_pwa_slug(text: &str) -> Option<&str> {
    const PREFIX: &str = "chrome-";
    let bytes = text.as_bytes();

    for (start, _) in text.match_indices(PREFIX) {
        let id_start = start + PREFIX.len();
        let mut end = id_start;
        while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
            end += 1;
        }
        if end == id_start {
            continue;
        }
        let rest = &text[end..];
        if rest.starts_with("-Default") {
            return Some(&text[start..end + "-Default".len()]);
        }
        if let Some(after) = rest.strip_prefix("-Profile_") {
            let digits = after.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 {
                return Some(&text[start..end + "-Profile_".len() + digits]);
            }
        }
    }
    None
}

/// Returns (is_chrome_pwa, Option<chrome_app_id_slug>).
/// Chrome PWA .desktop filenames look like:
///   com.google.Chrome.flextop.chrome-<appid>-Default.desktop
///   chrome-<appid>-Default.desktop  (older format)
/// The Icon value can also carry the `chrome-<appid>-Default` slug when the
/// launcher name does not. A Chrome-branded launcher without a complete slug
/// (such as `google-chrome.desktop`) is not a PWA.
fn detect_chrome_pwa(filename: &str, icon_value: &str) -> (bool, Option<String>) {
    let stem = filename.strip_suffix(".desktop").unwrap_or(filename);

    if let Some(slug) = chrome_pwa_slug(stem).or_else(|| chrome_pwa_slug(icon_value)) {
        return (true, Some(slug.to_string()));
    }

    (false, None)
}

// ──────────────────────────────────────────────────────────────────────────────
// Application state
// ──────────────────────────────────────────────────────────────────────────────

/// Which entries the list shows.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Filter {
    #[default]
    All,
    Pwa,
    Unsaved,
}

/// How the entries are laid out.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum ViewMode {
    #[default]
    Grid,
    List,
}

/// An icon preview uploaded to the GPU.
#[derive(Clone)]
struct IconTexture {
    tex: egui::TextureHandle,
    /// A single-colour symbolic icon, stored as a white mask to be tinted
    symbolic: bool,
}

/// How long an Icon= edit must settle before its preview is decoded.
const PREVIEW_DELAY: Duration = Duration::from_millis(250);
/// A long editing session must not leave a texture for every partial value.
const MAX_ICON_TEXTURES: usize = 96;

#[derive(Default)]
struct IconManagerApp {
    entries: Vec<DesktopEntry>,
    /// Index of the currently selected entry (for the detail pane)
    selected: Option<usize>,
    /// Search / filter string
    filter: String,
    /// Global status message (shown in the toolbar)
    global_status: String,
    /// Which subset of entries to show
    filter_mode: Filter,
    /// Grid of cards or a compact list
    view: ViewMode,
    /// Dark theme active
    dark: bool,
    /// Colours for the active theme
    palette: Palette,
    /// The app's own icon, shown in the header
    logo: Option<egui::TextureHandle>,
    /// Decoded icon previews by Icon= value; None caches "no preview"
    icon_textures: HashMap<String, Option<IconTexture>>,
    /// Least-recently-used order of `icon_textures`, to bound the cache.
    texture_order: VecDeque<String>,
    /// Icon= value used for the detail preview. It lags behind typing so a
    /// partial path or name isn't looked up and decoded on every keystroke.
    preview_value: String,
    /// Launcher the preview belongs to, so switching entries resets it.
    preview_owner: Option<PathBuf>,
    /// When a pending Icon= edit should become the preview value.
    preview_due: Option<Instant>,
    /// Every icon in the desktop's icon themes, for resolving Icon= names
    icon_index: icons::IconIndex,
    /// Icons folder (absolute path): default ~/Pictures/Icons, user-editable
    icons_dir: PathBuf,
    /// Editable text buffer for the icons dir path field
    icons_dir_input: String,
    /// Ordered list of directories to scan for .desktop files.
    /// Local (~/.local/share/applications) is first so it takes priority
    /// over system entries with the same filename.
    apps_dirs: Vec<PathBuf>,
    /// An open file picker, running on its own thread. A picker run on the
    /// UI thread stops the window answering the compositor; on Wayland that
    /// can get the app disconnected (it just vanishes) while the picker is up.
    picker: Option<mpsc::Receiver<Option<Picked>>>,
}

/// What a file picker returned, and what it was for.
enum Picked {
    /// An image for the entry whose .desktop file is `entry`.
    Icon { entry: PathBuf, file: PathBuf },
    /// A new icons folder.
    Folder(PathBuf),
}

impl Default for Palette {
    fn default() -> Self {
        Palette::light()
    }
}

impl IconManagerApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::install_fonts(&cc.egui_ctx);
        let dark = theme::system_prefers_dark(cc);
        let palette = Palette::for_mode(dark);
        theme::apply(&cc.egui_ctx, &palette);

        let logo = Some(cc.egui_ctx.load_texture(
            "app-logo",
            egui::ColorImage::from_rgba_unmultiplied(
                [icon_data::ICON_WIDTH as usize, icon_data::ICON_HEIGHT as usize],
                icon_data::ICON_RGBA,
            ),
            egui::TextureOptions::LINEAR,
        ));

        let home = dirs_next();
        // Scan local first (higher priority), then system-wide
        let apps_dirs = vec![
            home.join(".local/share/applications"),
            PathBuf::from("/usr/share/applications"),
            PathBuf::from("/usr/local/share/applications"),
        ];
        let icons_dir = home.join("Pictures/Icons");

        // Ensure icons directory exists
        if !icons_dir.exists() {
            let _ = fs::create_dir_all(&icons_dir);
        }

        let icons_dir_input = icons_dir.display().to_string();
        let mut app = Self {
            apps_dirs,
            icons_dir,
            icons_dir_input,
            dark,
            palette,
            logo,
            ..Default::default()
        };
        app.refresh_entries();
        app
    }

    fn refresh_entries(&mut self) {
        self.icon_index = icons::IconIndex::for_desktop();
        self.clear_textures();
        let previous = std::mem::take(&mut self.entries);
        let selected_path = self
            .selected
            .and_then(|i| previous.get(i))
            .map(|e| e.path.clone());
        self.selected = None;
        self.global_status = String::new();

        // Track filenames already loaded (local entries shadow system ones)
        let mut seen_filenames = std::collections::HashSet::new();
        let mut total_dirs_scanned = 0;

        for apps_dir in &self.apps_dirs.clone() {
            if !apps_dir.exists() {
                continue;
            }
            let dir = match fs::read_dir(apps_dir) {
                Ok(d) => d,
                Err(_) => continue,
            };
            total_dirs_scanned += 1;

            let mut paths: Vec<PathBuf> = dir
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("desktop"))
                .collect();
            paths.sort();

            for path in paths {
                // Use just the filename as the dedup key so local entries
                // shadow system entries with the same name
                let fname = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                if seen_filenames.contains(&fname) {
                    continue;
                }
                seen_filenames.insert(fname);

                if let Some(entry) = DesktopEntry::load(path) {
                    self.entries.push(carry_over_edits(entry, &previous));
                }
            }
        }

        // Sort all entries alphabetically by name
        self.entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

        // Reloading is not a Discard: keep the panel on the same launcher if
        // it still exists, including when its edits were carried over.
        self.selected = selected_path
            .as_deref()
            .and_then(|path| self.entries.iter().position(|e| e.path == path));

        self.global_status = format!(
            "Loaded {} entries from {} director{}",
            self.entries.len(),
            total_dirs_scanned,
            if total_dirs_scanned == 1 { "y" } else { "ies" }
        );
    }

    /// Install an image as `entry`'s icon and return its theme name.
    fn import_icon(&self, source: &Path, entry: &Path) -> Result<String, String> {
        let targets = install::Targets::for_user(&self.icons_dir);
        let ours = |p: &Path| {
            [&targets.hicolor, &targets.pixmaps, &targets.icons_dir]
                .iter()
                .any(|dir| p.starts_with(dir))
        };
        let current = self.entries.iter().find(|e| e.path == entry);
        let current_is_ours = current
            .and_then(|e| icons::resolve_icon_path(&e.icon_value, &self.icon_index))
            .is_some_and(|p| ours(&p));
        // Only the entry's own current icon name may be reused: any other
        // name with files in the user's folders belongs to another app.
        let own_name = current
            .filter(|_| current_is_ours)
            .and_then(|e| own_icon_name(&e.icon_value));

        // Names are taken by icons in system themes *and* by icons another
        // app put in the user's folders. Re-importing the entry's own current
        // name is the one case where overwriting is safe.
        let taken = |name: &str| {
            if own_name == Some(name) {
                return false;
            }
            install::present_on_disk(&targets, name)
                || icons::resolve_icon_path(name, &self.icon_index)
                    .is_some_and(|p| !ours(&p))
        };
        install::install_icon(source, entry, &targets, taken)
    }

    fn load_icon_texture(
        &mut self,
        ctx: &egui::Context,
        icon_value: &str,
    ) -> Option<IconTexture> {
        if icon_value.is_empty() {
            return None;
        }
        if let Some(cached) = self.icon_textures.get(icon_value) {
            touch_texture_order(&mut self.texture_order, icon_value);
            return cached.clone();
        }
        let loaded = icons::resolve_icon_path(icon_value, &self.icon_index)
            .and_then(|path| icons::decode(&path))
            .map(|icon| IconTexture {
                tex: ctx.load_texture(icon_value, icon.image, egui::TextureOptions::LINEAR),
                symbolic: icon.symbolic,
            });
        if let Some(old) = touch_texture_order(&mut self.texture_order, icon_value) {
            self.icon_textures.remove(&old);
        }
        while self.texture_order.len() > MAX_ICON_TEXTURES {
            if let Some(old) = self.texture_order.pop_front() {
                self.icon_textures.remove(&old);
            }
        }
        self.icon_textures.insert(icon_value.to_string(), loaded.clone());
        loaded
    }

    /// The value whose preview should be shown for a card or row: the open
    /// entry uses the settled value while its Icon= field is being typed in.
    fn preview_value_for(&self, idx: usize) -> String {
        let entry = &self.entries[idx];
        if self.selected == Some(idx)
            && self.preview_owner.as_deref() == Some(entry.path.as_path())
        {
            self.preview_value.clone()
        } else {
            entry.icon_value.clone()
        }
    }

    /// Commit a settled edit to the preview, scheduling a repaint if the
    /// timer hasn't expired yet (egui doesn't repaint on its own while idle).
    fn tick_preview(&mut self, ctx: &egui::Context) {
        if let Some(due) = self.preview_due {
            if Instant::now() >= due {
                self.commit_preview();
            } else {
                ctx.request_repaint_after(due - Instant::now());
            }
        }
    }

    fn commit_preview(&mut self) {
        self.preview_due = None;
        if let Some(sel) = self.selected.filter(|&s| s < self.entries.len()) {
            let entry = &self.entries[sel];
            if self.preview_owner.as_deref() == Some(entry.path.as_path()) {
                self.preview_value = entry.icon_value.clone();
            }
        }
    }

    /// Show a launcher's on-disk icon immediately (select, save, discard,
    /// picker); only typing is debounced.
    fn sync_preview(&mut self, sel: usize) {
        self.preview_value = self.entries[sel].icon_value.clone();
        self.preview_owner = Some(self.entries[sel].path.clone());
        self.preview_due = None;
    }

    fn clear_textures(&mut self) {
        self.icon_textures.clear();
        self.texture_order.clear();
    }
}

pub(crate) fn dirs_next() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/root"))
}

// ──────────────────────────────────────────────────────────────────────────────
// Drawing helpers
// ──────────────────────────────────────────────────────────────────────────────

fn text(s: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(s).size(size).color(color)
}

fn bold_text(s: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(s).size(size).color(color).family(theme::bold())
}

/// Small upper-case label above a group of controls.
fn section_label(ui: &mut egui::Ui, p: &Palette, s: &str) {
    ui.label(bold_text(s.to_uppercase(), 10.5, p.text_faint));
}

/// Filled accent button for the main action.
fn primary_button(p: &Palette, label: &str) -> egui::Button<'static> {
    egui::Button::new(bold_text(label, 13.0, p.on_accent))
        .fill(p.accent)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::from(8.0))
}

/// Outlined button for secondary actions.
fn secondary_button(p: &Palette, label: &str) -> egui::Button<'static> {
    egui::Button::new(text(label, 13.0, p.text))
        .fill(p.surface)
        .stroke(Stroke::new(1.0_f32, p.border_strong))
        .corner_radius(CornerRadius::from(8.0))
}

/// Square, borderless button holding a single glyph.
fn icon_button(ui: &mut egui::Ui, p: &Palette, glyph: &str, tip: &str) -> egui::Response {
    ui.add(
        egui::Button::new(text(glyph, 15.0, p.text_muted))
            .fill(p.surface_alt)
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::from(8.0))
            .min_size(Vec2::splat(32.0)),
    )
    .on_hover_text(tip)
    .on_hover_cursor(CursorIcon::PointingHand)
}

/// Lay out a single- or multi-line piece of text, ending in "…" when it
/// doesn't fit in `max_rows` lines of `width`.
fn layout_text(
    ui: &egui::Ui,
    s: &str,
    font: FontId,
    color: Color32,
    width: f32,
    max_rows: usize,
    halign: Align,
) -> Arc<egui::Galley> {
    let mut job = LayoutJob::simple(s.to_owned(), font, color, width);
    job.wrap.max_rows = max_rows;
    job.wrap.break_anywhere = max_rows == 1;
    job.wrap.overflow_character = Some('…');
    job.halign = halign;
    ui.fonts(|f| f.layout_job(job))
}

/// Paint a rounded "pill" badge with its top-left corner at `pos` and
/// return its rect.
fn paint_pill(ui: &egui::Ui, pos: Pos2, label: &str, fg: Color32, bg: Color32) -> Rect {
    let galley = layout_text(
        ui,
        label,
        FontId::new(10.0, theme::bold()),
        fg,
        f32::INFINITY,
        1,
        Align::LEFT,
    );
    let pad = egui::vec2(7.0, 2.5);
    let rect = Rect::from_min_size(pos, galley.size() + pad * 2.0);
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::from(rect.height() / 2.0), bg);
    painter.galley(rect.min + pad, galley, fg);
    rect
}

/// Width a pill with this label will take, for right-aligning a row of them.
fn pill_width(ui: &egui::Ui, label: &str) -> f32 {
    layout_text(ui, label, FontId::new(10.0, theme::bold()), Color32::WHITE, f32::INFINITY, 1, Align::LEFT)
        .size()
        .x
        + 14.0
}

/// Paint an icon texture fitted (aspect preserved) into `rect`, or a coloured
/// tile with the app's initial when there is no preview.
fn paint_icon(ui: &egui::Ui, p: &Palette, rect: Rect, icon: Option<&IconTexture>, name: &str) {
    let painter = ui.painter();
    let fit = |tex: &egui::TextureHandle, rect: Rect| {
        let size = tex.size_vec2();
        let scale = (rect.width() / size.x).min(rect.height() / size.y);
        Rect::from_center_size(rect.center(), size * scale)
    };
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    match icon {
        // Symbolic icons are plain shapes: draw them on a tinted tile, in
        // the tile's colour, so they read like app icons in both themes.
        Some(icon) if icon.symbolic => {
            let (fg, bg) = p.tint_for(name);
            painter.rect_filled(rect, CornerRadius::from(rect.width() * 0.24), bg);
            let inner = rect.shrink(rect.width() * 0.24);
            painter.image(icon.tex.id(), fit(&icon.tex, inner), uv, fg);
        }
        Some(icon) => {
            painter.image(icon.tex.id(), fit(&icon.tex, rect), uv, Color32::WHITE);
        }
        None => {
            let (fg, bg) = p.tint_for(name);
            painter.rect_filled(rect, CornerRadius::from(rect.width() * 0.24), bg);
            let initial = name
                .chars()
                .find(|c| c.is_alphanumeric())
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "?".into());
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                initial,
                FontId::new(rect.height() * 0.46, theme::bold()),
                fg,
            );
        }
    }
}

/// Drop shadow under a card.
fn paint_shadow(ui: &egui::Ui, p: &Palette, rect: Rect, rounding: f32, lift: f32) {
    let shadow = egui::epaint::Shadow {
        offset: [0, lift.round() as i8],
        blur: (lift * 3.0).round() as u8,
        spread: 0,
        color: p.shadow,
    };
    ui.painter().add(shadow.as_shape(rect, CornerRadius::from(rounding)));
}

// ──────────────────────────────────────────────────────────────────────────────
// eframe App implementation
// ──────────────────────────────────────────────────────────────────────────────

impl eframe::App for IconManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.show(ctx);
    }
}

impl IconManagerApp {
    /// Draws one frame. Split from `update` so UI tests can run it without an eframe frame.
    fn show(&mut self, ctx: &egui::Context) {
        self.poll_picker();
        self.tick_preview(ctx);
        self.handle_shortcuts(ctx);
        self.draw_header(ctx);
        self.draw_status_bar(ctx);

        if let Some(sel) = self.selected.filter(|&s| s < self.entries.len()) {
            let p = self.palette;
            egui::SidePanel::right("detail_panel")
                .default_width(380.0)
                .min_width(320.0)
                .max_width(560.0)
                .frame(
                    egui::Frame::NONE
                        .fill(p.surface)
                        .stroke(Stroke::new(1.0_f32, p.border)),
                )
                .show(ctx, |ui| {
                    self.draw_detail_panel(ui, ctx, sel);
                });
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(self.palette.bg)
                    .inner_margin(egui::Margin {
                        left: 20,
                        right: 12,
                        top: 16,
                        bottom: 0,
                    }),
            )
            .show(ctx, |ui| {
                self.draw_entries(ui, ctx);
            });
    }
}

impl IconManagerApp {
    fn set_dark(&mut self, ctx: &egui::Context, dark: bool) {
        self.dark = dark;
        self.palette = Palette::for_mode(dark);
        theme::apply(ctx, &self.palette);
    }

    /// Ctrl+S saves the open entry; Escape closes the detail panel.
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let Some(sel) = self.selected.filter(|&s| s < self.entries.len()) else {
            return;
        };
        let (save, close) = ctx.input(|i| {
            (
                i.modifiers.command && i.key_pressed(egui::Key::S),
                i.key_pressed(egui::Key::Escape),
            )
        });
        if save && self.entries[sel].modified {
            self.save_entry(sel);
        }
        if close && ctx.memory(|m| m.focused().is_none()) {
            self.selected = None;
        }
    }

    fn save_entry(&mut self, sel: usize) {
        let name = self.entries[sel].name.clone();
        match self.entries[sel].save() {
            Ok(SaveLocation::Original) => self.global_status = format!("Saved {name}"),
            Ok(SaveLocation::LocalCopy(path)) => {
                self.global_status = format!("Saved a local copy of {name}: {}", path.display());
            }
            Err(e) => self.entries[sel].status = Some(format!("✖ {e}")),
        }
        self.sync_preview(sel);
    }

    fn discard_entry(&mut self, sel: usize) {
        let path = self.entries[sel].path.clone();
        if let Some(fresh) = DesktopEntry::load(path) {
            self.entries[sel] = fresh;
        }
        self.sync_preview(sel);
    }

    fn matches(&self, e: &DesktopEntry, needle: &str) -> bool {
        let in_subset = match self.filter_mode {
            Filter::All => true,
            Filter::Pwa => e.is_chrome_pwa,
            Filter::Unsaved => e.modified,
        };
        in_subset
            && (needle.is_empty()
                || e.name.to_lowercase().contains(needle)
                || e.icon_value.to_lowercase().contains(needle))
    }

    // ── Header: title, search, filters ───────────────────────────────────────

    fn draw_header(&mut self, ctx: &egui::Context) {
        let p = self.palette;
        egui::TopBottomPanel::top("header")
            .frame(
                egui::Frame::NONE
                    .fill(p.surface)
                    .inner_margin(egui::Margin::symmetric(20, 14)),
            )
            .show(ctx, |ui| {
                // Row 1: logo, title, view & theme controls
                ui.horizontal(|ui| {
                    if let Some(logo) = &self.logo {
                        let (rect, _) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
                        ui.painter().image(
                            logo.id(),
                            rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(bold_text("Desktop Icon Manager", 17.0, p.text));
                        let pwas = self.entries.iter().filter(|e| e.is_chrome_pwa).count();
                        ui.label(text(
                            format!("{} applications  ·  {} web apps", self.entries.len(), pwas),
                            12.0,
                            p.text_muted,
                        ));
                    });

                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        let (glyph, tip) = if self.dark {
                            ("☀", "Switch to light theme")
                        } else {
                            ("🌙", "Switch to dark theme")
                        };
                        if icon_button(ui, &p, glyph, tip).clicked() {
                            self.set_dark(ctx, !self.dark);
                        }
                        if icon_button(ui, &p, "⟳", "Reload all .desktop files").clicked() {
                            self.refresh_entries();
                        }
                        ui.add_space(4.0);
                        // Right-to-left layout: List is added first so it
                        // ends up on the right, reading "Grid | List".
                        segmented(ui, &p, &mut self.view, &[(ViewMode::List, "List"), (ViewMode::Grid, "Grid")]);
                    });
                });

                ui.add_space(12.0);

                // Row 2: search box and filter chips
                ui.horizontal(|ui| {
                    egui::Frame::NONE
                        .fill(p.surface_alt)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(CornerRadius::from(10.0))
                        .inner_margin(egui::Margin::symmetric(10, 3))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(text("🔍", 13.0, p.text_faint));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.filter)
                                        .frame(false)
                                        .hint_text(text("Search apps or icon names…", 13.0, p.text_faint))
                                        .font(FontId::proportional(13.5))
                                        .desired_width(260.0),
                                );
                                let clear = egui::Button::new(text("✖", 11.0, p.text_faint)).frame(false);
                                if ui
                                    .add_visible(!self.filter.is_empty(), clear)
                                    .on_hover_text("Clear search")
                                    .clicked()
                                {
                                    self.filter.clear();
                                }
                            });
                        });

                    ui.add_space(8.0);

                    let pwas = self.entries.iter().filter(|e| e.is_chrome_pwa).count();
                    let unsaved = self.entries.iter().filter(|e| e.modified).count();
                    for (mode, label, count) in [
                        (Filter::All, "All", self.entries.len()),
                        (Filter::Pwa, "Web apps", pwas),
                        (Filter::Unsaved, "Unsaved", unsaved),
                    ] {
                        let on = self.filter_mode == mode;
                        let (fg, fill, stroke) = if on {
                            (p.accent, p.accent_soft, p.accent)
                        } else {
                            (p.text_muted, p.surface, p.border)
                        };
                        let label = if on {
                            bold_text(format!("{label}  {count}"), 12.5, fg)
                        } else {
                            text(format!("{label}  {count}"), 12.5, fg)
                        };
                        let chip = egui::Button::new(label)
                            .fill(fill)
                            .stroke(Stroke::new(1.0_f32, stroke))
                            .corner_radius(CornerRadius::from(15.0))
                            .min_size(Vec2::new(0.0, 30.0));
                        if ui.add(chip).on_hover_cursor(CursorIcon::PointingHand).clicked() {
                            self.filter_mode = mode;
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(text(&self.global_status, 12.0, p.text_muted))
                                .truncate(),
                        );
                    });
                });
            });
    }

    // ── Status bar: icons folder & scanned dirs ──────────────────────────────

    fn draw_status_bar(&mut self, ctx: &egui::Context) {
        let p = self.palette;
        egui::TopBottomPanel::bottom("statusbar")
            .frame(
                egui::Frame::NONE
                    .fill(p.surface)
                    .inner_margin(egui::Margin::symmetric(20, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(bold_text("Icon folder", 12.0, p.text_muted));

                    let input_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.icons_dir_input)
                            .desired_width(320.0)
                            .font(FontId::monospace(12.0))
                            .margin(egui::vec2(8.0, 4.0))
                            .hint_text("/absolute/path/to/icons"),
                    );

                    // Commit on Enter or focus-loss
                    if input_resp.lost_focus() {
                        let new_path = PathBuf::from(self.icons_dir_input.trim());
                        if new_path.is_absolute() {
                            if !new_path.exists() {
                                let _ = fs::create_dir_all(&new_path);
                            }
                            self.icons_dir = new_path;
                            self.icons_dir_input = self.icons_dir.display().to_string();
                            self.global_status =
                                format!("Icon folder set to {}", self.icons_dir.display());
                        } else {
                            // Reset the text field to current valid value
                            self.icons_dir_input = self.icons_dir.display().to_string();
                            self.global_status =
                                "Icon folder must be an absolute path (starting with /)".to_string();
                        }
                    }

                    // Browse button: native folder picker
                    let idle = self.picker.is_none();
                    if ui
                        .add_enabled(idle, secondary_button(&p, "Browse…").min_size(Vec2::new(0.0, 28.0)))
                        .on_hover_text("Browse for icon folder")
                        .clicked()
                    {
                        let start = self.icons_dir.clone();
                        self.open_picker(ctx, move || {
                            rfd::FileDialog::new()
                                .set_title("Select Icons Folder")
                                .set_directory(start)
                                .pick_folder()
                                .map(Picked::Folder)
                        });
                    }

                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        let dirs_str = self
                            .apps_dirs
                            .iter()
                            .filter(|d| d.exists())
                            .map(|d| d.display().to_string())
                            .collect::<Vec<_>>()
                            .join("  ·  ");
                        ui.add(
                            egui::Label::new(text(format!("Scanning  {dirs_str}"), 11.0, p.text_faint))
                                .truncate(),
                        );
                    });
                });
            });
    }

    // ── Entry grid / list ────────────────────────────────────────────────────

    fn draw_entries(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = self.palette;
        let needle = self.filter.to_lowercase();
        let filtered: Vec<usize> = (0..self.entries.len())
            .filter(|&i| self.matches(&self.entries[i], &needle))
            .collect();

        ui.horizontal(|ui| {
            let title = match self.filter_mode {
                Filter::All => "All applications",
                Filter::Pwa => "Chrome web apps",
                Filter::Unsaved => "Unsaved changes",
            };
            ui.label(bold_text(title, 15.0, p.text));
            ui.label(text(
                if filtered.len() == self.entries.len() {
                    format!("{}", filtered.len())
                } else {
                    format!("{} of {}", filtered.len(), self.entries.len())
                },
                13.0,
                p.text_faint,
            ));
        });
        ui.add_space(10.0);

        if filtered.is_empty() {
            ui.add_space(60.0);
            ui.vertical_centered(|ui| {
                ui.label(text("🔍", 32.0, p.text_faint));
                ui.add_space(6.0);
                ui.label(bold_text("Nothing here", 15.0, p.text));
                ui.label(text(
                    match (self.filter_mode, needle.is_empty()) {
                        (Filter::Unsaved, true) => "Every change has been saved.",
                        (Filter::Pwa, true) => "No Chrome web apps were found.",
                        _ => "No applications match your search.",
                    },
                    13.0,
                    p.text_muted,
                ));
            });
            return;
        }

        ScrollArea::vertical()
            .id_salt("entry_list")
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                ui.add_space(2.0);
                match self.view {
                    ViewMode::Grid => self.draw_grid(ui, ctx, &filtered),
                    ViewMode::List => self.draw_list(ui, ctx, &filtered),
                }
                ui.add_space(16.0);
            });
    }

    fn draw_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, filtered: &[usize]) {
        const GAP: f32 = 12.0;
        const MIN_W: f32 = 136.0;
        const CARD_H: f32 = 150.0;

        // Leave room for the floating scroll bar on the right.
        let avail = ui.available_width() - 8.0;
        let cols = (((avail + GAP) / (MIN_W + GAP)).floor() as usize).max(1);
        let card_w = ((avail - GAP * (cols - 1) as f32) / cols as f32).min(200.0);
        let size = Vec2::new(card_w, CARD_H);

        for row in filtered.chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = GAP;
                for &idx in row {
                    self.grid_card(ui, ctx, idx, size);
                }
            });
            ui.add_space(GAP - ui.spacing().item_spacing.y);
        }
    }

    fn grid_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, idx: usize, size: Vec2) {
        let p = self.palette;
        let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
        if resp.clicked() {
            self.selected = Some(idx);
        }
        if !ui.is_rect_visible(rect) {
            return;
        }
        let icon_value = self.preview_value_for(idx);
        let tex = self.load_icon_texture(ctx, &icon_value);
        let e = &self.entries[idx];
        let selected = self.selected == Some(idx);
        let hovered = resp.hovered();
        if hovered {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }

        let (fill, stroke) = if selected {
            (p.accent_soft, Stroke::new(1.5_f32, p.accent))
        } else if hovered {
            (p.surface, Stroke::new(1.0_f32, p.border_strong))
        } else {
            (p.surface, Stroke::new(1.0_f32, p.border))
        };
        paint_shadow(ui, &p, rect, 12.0, if hovered || selected { 4.0 } else { 1.5 });
        ui.painter().rect(rect, CornerRadius::from(12.0), fill, stroke, egui::StrokeKind::Inside);

        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.center().x, rect.top() + 22.0 + 30.0),
            Vec2::splat(60.0),
        );
        paint_icon(ui, &p, icon_rect, tex.as_ref(), &e.name);

        let galley = layout_text(
            ui,
            &e.name,
            FontId::proportional(13.0),
            p.text,
            rect.width() - 20.0,
            2,
            Align::Center,
        );
        ui.painter()
            .galley(Pos2::new(rect.center().x, icon_rect.bottom() + 12.0), galley, p.text);

        if e.is_chrome_pwa {
            let bg = if selected { p.surface } else { p.accent_soft };
            paint_pill(ui, rect.left_top() + egui::vec2(8.0, 8.0), "PWA", p.accent, bg);
        }
        if e.modified {
            ui.painter()
                .circle_filled(rect.right_top() + egui::vec2(-13.0, 13.0), 4.5, p.warning);
        } else if e.status.as_deref().is_some_and(|s| s.starts_with('✔')) {
            ui.painter().text(
                rect.right_top() + egui::vec2(-13.0, 13.0),
                Align2::CENTER_CENTER,
                "✔",
                FontId::proportional(12.0),
                p.success,
            );
        }

        resp.on_hover_text(&e.name);
    }

    fn draw_list(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, filtered: &[usize]) {
        const ROW_H: f32 = 56.0;
        let width = ui.available_width() - 8.0;
        let p = self.palette;

        // One card holding all rows, separated by hairlines.
        let total = Rect::from_min_size(
            ui.cursor().min,
            Vec2::new(width, ROW_H * filtered.len() as f32),
        );
        paint_shadow(ui, &p, total, 12.0, 1.5);
        ui.painter()
            .rect(total, CornerRadius::from(12.0), p.surface, Stroke::new(1.0_f32, p.border), egui::StrokeKind::Inside);

        ui.spacing_mut().item_spacing.y = 0.0;
        for (n, &idx) in filtered.iter().enumerate() {
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
            if resp.clicked() {
                self.selected = Some(idx);
            }
            if !ui.is_rect_visible(rect) {
                continue;
            }
            let icon_value = self.entries[idx].icon_value.clone();
            let tex = self.load_icon_texture(ctx, &icon_value);
            let e = &self.entries[idx];
            let selected = self.selected == Some(idx);
            let hovered = resp.hovered();
            if hovered {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }

            // Round only the outer corners of the first and last rows.
            let r = 12.0;
            let rounding = CornerRadius {
                nw: if n == 0 { r as u8 } else { 0 },
                ne: if n == 0 { r as u8 } else { 0 },
                sw: if n + 1 == filtered.len() { r as u8 } else { 0 },
                se: if n + 1 == filtered.len() { r as u8 } else { 0 },
            };
            let inner = rect.shrink(1.0);
            if selected {
                ui.painter().rect_filled(inner, rounding, p.accent_soft);
                ui.painter().rect_filled(
                    Rect::from_min_size(inner.min, Vec2::new(3.0, inner.height())),
                    CornerRadius { nw: rounding.nw, sw: rounding.sw, ..Default::default() },
                    p.accent,
                );
            } else if hovered {
                ui.painter().rect_filled(inner, rounding, p.surface_alt);
            }
            if n > 0 {
                ui.painter().hline(
                    rect.x_range().shrink(16.0),
                    rect.top(),
                    Stroke::new(1.0_f32, p.border),
                );
            }

            let icon_rect = Rect::from_min_size(
                Pos2::new(rect.left() + 16.0, rect.center().y - 18.0),
                Vec2::splat(36.0),
            );
            paint_icon(ui, &p, icon_rect, tex.as_ref(), &e.name);

            // Badges, right-aligned
            let mut badges: Vec<(&str, Color32, Color32)> = Vec::new();
            if e.is_chrome_pwa {
                badges.push(("PWA", p.accent, if selected { p.surface } else { p.accent_soft }));
            }
            if e.modified {
                badges.push(("Unsaved", p.warning, p.warning_soft));
            } else if e.status.as_deref().is_some_and(|s| s.starts_with('✔')) {
                badges.push(("Saved", p.success, p.success_soft));
            }
            let mut x = rect.right() - 16.0;
            for (label, fg, bg) in badges.iter().rev() {
                x -= pill_width(ui, label);
                let pill = paint_pill(ui, Pos2::new(x, rect.center().y - 9.0), label, *fg, *bg);
                x = pill.left() - 6.0;
            }

            let text_left = icon_rect.right() + 14.0;
            let text_w = (x - text_left - 12.0).max(40.0);
            let name = layout_text(
                ui,
                &e.name,
                FontId::new(14.0, theme::bold()),
                p.text,
                text_w,
                1,
                Align::LEFT,
            );
            let value = if e.icon_value.is_empty() { "(no icon set)" } else { &e.icon_value };
            let sub = layout_text(
                ui,
                value,
                FontId::monospace(11.5),
                p.text_muted,
                text_w,
                1,
                Align::LEFT,
            );
            let block_h = name.size().y + 2.0 + sub.size().y;
            let top = rect.center().y - block_h / 2.0;
            let name_h = name.size().y;
            ui.painter().galley(Pos2::new(text_left, top), name, p.text);
            ui.painter()
                .galley(Pos2::new(text_left, top + name_h + 2.0), sub, p.text_muted);
        }
    }

    // ── Detail / edit panel ──────────────────────────────────────────────────

    fn draw_detail_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, sel: usize) {
        let p = self.palette;

        // Sticky footer with the status message and Save / Discard.
        egui::TopBottomPanel::bottom("detail_footer")
            .frame(
                egui::Frame::NONE
                    .fill(p.surface)
                    .inner_margin(egui::Margin::symmetric(20, 14)),
            )
            .show_inside(ui, |ui| {
                if let Some(s) = self.entries[sel].status.clone() {
                    let (fg, bg) = if s.starts_with('✔') {
                        (p.success, p.success_soft)
                    } else if s.starts_with('✖') {
                        (p.danger, p.danger_soft)
                    } else {
                        (p.warning, p.warning_soft)
                    };
                    egui::Frame::NONE
                        .fill(bg)
                        .corner_radius(CornerRadius::from(8.0))
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(text(s, 12.5, fg));
                        });
                    ui.add_space(10.0);
                }

                let modified = self.entries[sel].modified;
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - 8.0) / 2.0;
                    let size = Vec2::new(w, 36.0);
                    if ui
                        .add_enabled(modified, secondary_button(&p, "Discard").min_size(size))
                        .on_hover_text("Reload this entry from disk")
                        .clicked()
                    {
                        self.discard_entry(sel);
                    }
                    if ui
                        .add_enabled(modified, primary_button(&p, "Save changes").min_size(size))
                        .on_hover_text("Write changes to the .desktop file  (Ctrl+S)")
                        .clicked()
                    {
                        self.save_entry(sel);
                    }
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(p.surface)
                    .inner_margin(egui::Margin { left: 20, right: 20, top: 16, bottom: 8 }),
            )
            .show_inside(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt("detail_scroll")
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        self.draw_detail_body(ui, ctx, sel);
                    });
            });
    }

    fn draw_detail_body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, sel: usize) {
        let p = self.palette;
        if self.preview_owner.as_deref() != Some(self.entries[sel].path.as_path()) {
            self.sync_preview(sel);
        }

        ui.horizontal(|ui| {
            section_label(ui, &p, "Edit entry");
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let close = egui::Button::new(text("✖", 12.0, p.text_muted))
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE)
                    .min_size(Vec2::splat(26.0));
                if ui.add(close).on_hover_text("Close  (Esc)").clicked() {
                    self.selected = None;
                }
            });
        });
        ui.add_space(8.0);

        // ── Hero: big icon, name, file name ─────────────────────────────────
        let icon_value = self.preview_value_for(sel);
        let tex = self.load_icon_texture(ctx, &icon_value);
        let e = &self.entries[sel];
        let name = e.name.clone();
        let file_name = e
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let is_pwa = e.is_chrome_pwa;
        let is_user = e.path.starts_with(dirs_next());

        egui::Frame::NONE
            .fill(p.surface_alt)
            .corner_radius(CornerRadius::from(14.0))
            .inner_margin(egui::Margin::symmetric(16, 20))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    let (well, _) = ui.allocate_exact_size(Vec2::splat(112.0), Sense::hover());
                    ui.painter().rect(
                        well,
                        CornerRadius::from(24.0),
                        p.surface,
                        Stroke::new(1.0_f32, p.border),
                        egui::StrokeKind::Inside,
                    );
                    paint_icon(ui, &p, well.shrink(16.0), tex.as_ref(), &name);
                    ui.add_space(10.0);
                    ui.add(egui::Label::new(bold_text(&name, 18.0, p.text)).wrap());
                    ui.add(egui::Label::new(text(&file_name, 11.5, p.text_muted)).truncate());
                    ui.add_space(4.0);
                    let tags = format!(
                        "{}{}",
                        if is_user { "User entry" } else { "System entry" },
                        if is_pwa { "  ·  Chrome web app" } else { "" }
                    );
                    ui.label(text(tags, 11.5, p.text_faint));
                });
            });

        ui.add_space(18.0);

        // ── Icon ────────────────────────────────────────────────────────────
        section_label(ui, &p, "Icon");
        ui.add_space(2.0);
        let (icon_changed, committed) = {
            let entry = &mut self.entries[sel];
            let before = entry.icon_value.clone();
            let response = ui.add(
                egui::TextEdit::singleline(&mut entry.icon_value)
                    .desired_width(f32::INFINITY)
                    .font(FontId::monospace(13.0))
                    .margin(egui::vec2(10.0, 8.0))
                    .hint_text("Theme name (e.g. firefox) or absolute path"),
            );
            // Enter and focus-loss are deliberate commits; don't make the
            // user wait for the typing debounce in that case.
            let enter = ui.ctx().input(|i| i.key_pressed(egui::Key::Enter));
            let committed = (enter && response.has_focus()) || response.lost_focus();
            (entry.icon_value != before, committed)
        };
        if icon_changed {
            self.entries[sel].modified = true;
            self.entries[sel].status = None;
            if committed {
                self.preview_value = self.entries[sel].icon_value.clone();
                self.preview_due = None;
            } else {
                self.preview_due = Some(Instant::now() + PREVIEW_DELAY);
            }
        }

        ui.add_space(6.0);
        let choose = ui
            .add_enabled(
                self.picker.is_none(),
                secondary_button(&p, "Choose image…")
                    .min_size(Vec2::new(ui.available_width(), 34.0)),
            )
            .on_hover_cursor(CursorIcon::PointingHand);
        ui.add_space(2.0);
        ui.add(
            egui::Label::new(text(
                format!(
                    "Copied to {} and installed into your icon theme at every size, so docks and launchers pick it up.",
                    self.icons_dir.display()
                ),
                11.5,
                p.text_faint,
            ))
            .wrap(),
        );

        if choose.clicked() {
            let entry = self.entries[sel].path.clone();
            self.open_picker(ctx, move || {
                rfd::FileDialog::new()
                    .add_filter("Images", &["png", "jpg", "jpeg", "svg", "ico", "bmp", "webp"])
                    .set_title("Select Icon Image")
                    .pick_file()
                    .map(|file| Picked::Icon { entry, file })
            });
        }

        // ── Chrome PWA ──────────────────────────────────────────────────────
        if is_pwa {
            ui.add_space(18.0);
            section_label(ui, &p, "Chrome web app");
            ui.add_space(2.0);
            egui::Frame::NONE
                .fill(p.surface_alt)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(CornerRadius::from(10.0))
                .inner_margin(egui::Margin::same(14))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(text("App ID", 11.5, p.text_muted));
                    let chrome_id = self.entries[sel]
                        .chrome_app_id
                        .clone()
                        .unwrap_or_else(|| "(not detected)".to_string());
                    ui.add(
                        egui::Label::new(
                            RichText::new(chrome_id).monospace().size(12.0).color(p.text),
                        )
                        .wrap(),
                    );
                    ui.add_space(8.0);

                    ui.label(text("StartupWMClass", 11.5, p.text_muted));
                    let wm_changed = {
                        let entry = &mut self.entries[sel];
                        let mut wm_val = entry.startup_wm_class.clone().unwrap_or_default();
                        let before = wm_val.clone();
                        ui.add(
                            egui::TextEdit::singleline(&mut wm_val)
                                .desired_width(f32::INFINITY)
                                .font(FontId::monospace(12.5))
                                .margin(egui::vec2(10.0, 7.0))
                                .hint_text("chrome-<appid>-Default"),
                        );
                        // Only store an edit: storing the empty field of an
                        // entry without the key would make Save add one.
                        let changed = wm_val != before;
                        if changed {
                            entry.startup_wm_class = Some(wm_val);
                        }
                        changed
                    };
                    if wm_changed {
                        self.entries[sel].modified = true;
                    }

                    ui.add_space(6.0);
                    if ui
                        .add(secondary_button(&p, "⚡  Fill from app ID"))
                        .on_hover_text(
                            "Sets StartupWMClass to the app's original icon name\n\
                             (chrome-<appid>-Default), so the dock groups its\n\
                             windows under your custom icon.",
                        )
                        .clicked()
                    {
                        let slug = self.entries[sel]
                            .chrome_app_id
                            .clone()
                            .unwrap_or_else(|| self.entries[sel].icon_value.clone());
                        self.entries[sel].startup_wm_class = Some(slug);
                        self.entries[sel].modified = true;
                        self.entries[sel].status = Some("WMClass set, save to apply".into());
                    }
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(text(
                            "Without it, the dock may show Chrome's icon for this app's windows.",
                            11.5,
                            p.text_faint,
                        ))
                        .wrap(),
                    );
                });
        }

        // ── File ────────────────────────────────────────────────────────────
        ui.add_space(18.0);
        section_label(ui, &p, "File");
        ui.add_space(2.0);
        let path = self.entries[sel].path.display().to_string();
        ui.add(
            egui::Label::new(RichText::new(path).monospace().size(11.5).color(p.text_muted))
                .wrap(),
        );
        ui.add_space(8.0);
    }

    /// Run a file picker on its own thread; `poll_picker` collects the result.
    fn open_picker(
        &mut self,
        ctx: &egui::Context,
        pick: impl FnOnce() -> Option<Picked> + Send + 'static,
    ) {
        if self.picker.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(pick());
            ctx.request_repaint();
        });
        self.picker = Some(rx);
    }

    fn poll_picker(&mut self) {
        let Some(rx) = &self.picker else { return };
        let picked = match rx.try_recv() {
            Ok(picked) => picked,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        self.picker = None;
        match picked {
            Some(Picked::Icon { entry, file }) => self.apply_image(&entry, &file),
            Some(Picked::Folder(dir)) => {
                if let Err(e) = fs::create_dir_all(&dir) {
                    self.global_status = format!("Could not create {}: {e}", dir.display());
                    return;
                }
                self.icons_dir = dir;
                self.icons_dir_input = self.icons_dir.display().to_string();
                self.global_status = format!("Icon folder set to {}", self.icons_dir.display());
            }
            None => {}
        }
    }

    /// Install a picked image into the icon theme and point the entry's
    /// Icon= at it. The entry is found by path: the list may have been
    /// reloaded while the picker was open.
    fn apply_image(&mut self, entry: &Path, file: &Path) {
        let Some(sel) = self.entries.iter().position(|e| e.path == entry) else {
            self.global_status = "The entry was reloaded while choosing; pick the image again".into();
            return;
        };
        match self.import_icon(file, entry) {
            Ok(theme_name) => {
                // The new icon is now in the theme: re-index and drop
                // cached previews so it (and anything it replaced) reloads.
                self.icon_index = icons::IconIndex::for_desktop();
                self.clear_textures();

                self.entries[sel].icon_value = theme_name.clone();
                self.entries[sel].modified = true;
                self.entries[sel].status =
                    Some(format!("✔ Icon set to \"{theme_name}\", save to apply"));
                self.sync_preview(sel);
                self.global_status = format!(
                    "Installed icon \"{theme_name}\"; the dock and launcher update on save"
                );
            }
            Err(e) => {
                self.entries[sel].status = Some(format!("✖ {e}"));
            }
        }
    }
}

/// A row of mutually exclusive pill buttons inside a rounded track.
fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, p: &Palette, value: &mut T, options: &[(T, &str)]) {
    egui::Frame::NONE
        .fill(p.surface_alt)
        .corner_radius(CornerRadius::from(9.0))
        .inner_margin(egui::Margin::same(3))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.horizontal(|ui| {
                for (opt, label) in options {
                    let on = *value == *opt;
                    let btn = egui::Button::new(if on {
                        bold_text(*label, 12.5, p.text)
                    } else {
                        text(*label, 12.5, p.text_muted)
                    })
                    .fill(if on { p.surface } else { Color32::TRANSPARENT })
                    .stroke(if on { Stroke::new(1.0_f32, p.border) } else { Stroke::NONE })
                    .corner_radius(CornerRadius::from(7.0))
                    .min_size(Vec2::new(54.0, 26.0));
                    if ui.add(btn).on_hover_cursor(CursorIcon::PointingHand).clicked() {
                        *value = *opt;
                    }
                }
            });
        });
}

// ──────────────────────────────────────────────────────────────────────────────
// Entry point
// ──────────────────────────────────────────────────────────────────────────────

fn main() -> eframe::Result<()> {
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Desktop Icon Manager")
            .with_app_id("desktop-icon-manager")  // sets WM_CLASS -must match .desktop filename
            .with_inner_size([1100.0, 700.0])
            .with_min_inner_size([800.0, 500.0])
            .with_icon(load_app_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "Desktop Icon Manager",
        native_options,
        Box::new(|cc| Ok(Box::new(IconManagerApp::new(cc)))),
    )
}

fn load_app_icon() -> egui::IconData {
    egui::IconData {
        rgba:   icon_data::ICON_RGBA.to_vec(),
        width:  icon_data::ICON_WIDTH,
        height: icon_data::ICON_HEIGHT,
    }
}

#[cfg(test)]
mod ui_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn entry_file(tag: &str, name: &str, content: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dim-save-{tag}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn only_the_entrys_own_icon_name_is_reusable() {
        assert_eq!(own_icon_name("notes-custom"), Some("notes-custom"));
        assert_eq!(own_icon_name("org.gnome.Notes"), Some("org.gnome.Notes"));
        assert_eq!(own_icon_name("/home/u/Icons/notes-custom.png"), Some("notes-custom"));
        assert_eq!(own_icon_name("~/Icons/music.svg"), Some("music"));
        assert_eq!(own_icon_name(""), None);
    }

    const PWA: &str = "com.google.Chrome.flextop.chrome-abc-Default.desktop";

    #[test]
    fn chrome_pwa_detection_requires_a_complete_app_id_slug() {
        let cases = [
            // Ordinary Chrome launchers are not web apps.
            ("google-chrome.desktop", "google-chrome", false, None),
            ("com.google.Chrome.desktop", "com.google.Chrome", false, None),
            // Flextop and older filename formats keep their exact slug.
            (
                "com.google.Chrome.flextop.chrome-abc-Default.desktop",
                "chrome-abc-Default",
                true,
                Some("chrome-abc-Default"),
            ),
            (
                "chrome-xyz-Default.desktop",
                "",
                true,
                Some("chrome-xyz-Default"),
            ),
            // The Icon alone can identify a PWA when the filename cannot.
            (
                "some-app.desktop",
                "chrome-xyz-Default",
                true,
                Some("chrome-xyz-Default"),
            ),
            // Apps installed in another Chrome profile.
            (
                "com.google.Chrome.flextop.chrome-abc-Profile_1.desktop",
                "chrome-abc-Profile_1",
                true,
                Some("chrome-abc-Profile_1"),
            ),
            ("chrome-abc-Profile_.desktop", "", false, None),
            // Truncated and empty app IDs must not be detected.
            ("chrome-xyz.desktop", "google-chrome", false, None),
            ("chrome--Default.desktop", "chrome--Default", false, None),
            ("google-chrome.desktop", "chrome-xyz", false, None),
        ];

        for (filename, icon, expected_is_pwa, expected_slug) in cases {
            let (is_pwa, slug) = detect_chrome_pwa(filename, icon);
            let context = format!("filename: {filename}, icon: {icon}");
            assert_eq!(is_pwa, expected_is_pwa, "{context}");
            assert_eq!(slug.as_deref(), expected_slug, "{context}");
        }
    }

    fn draft(path: &str, icon: &str, modified: bool) -> DesktopEntry {
        DesktopEntry {
            path: PathBuf::from(path),
            name: "App".into(),
            icon_value: icon.into(),
            is_chrome_pwa: false,
            chrome_app_id: None,
            startup_wm_class: Some("wm-class".into()),
            modified,
            status: Some("✔ Icon set, save to apply".into()),
        }
    }

    #[test]
    fn the_texture_cache_forgets_the_least_recently_used_icon() {
        let mut order: VecDeque<String> = (0..MAX_ICON_TEXTURES)
            .map(|i| format!("icon-{i}"))
            .collect();
        let evicted = touch_texture_order(&mut order, "fresh");
        assert_eq!(evicted.as_deref(), Some("icon-0"));
        assert_eq!(order.len(), MAX_ICON_TEXTURES);
        assert_eq!(order.back().unwrap(), "fresh");
        assert!(!order.iter().any(|k| k == "icon-0"));
    }

    #[test]
    fn touching_a_cached_icon_moves_it_to_the_back() {
        let mut order: VecDeque<String> = (0..MAX_ICON_TEXTURES - 1)
            .map(|i| format!("icon-{i}"))
            .collect();
        assert_eq!(touch_texture_order(&mut order, "icon-0"), None);
        assert_eq!(order.back().unwrap(), "icon-0");
        assert_eq!(order.len(), MAX_ICON_TEXTURES - 1);
    }

    #[test]
    fn refresh_carries_unsaved_edits_onto_the_fresh_entry() {
        let fresh = draft("/apps/app.desktop", "old-icon", false);
        let old = draft("/apps/app.desktop", "new-icon", true);
        let carried = carry_over_edits(fresh, &[old]);
        assert_eq!(carried.icon_value, "new-icon");
        assert_eq!(carried.startup_wm_class.as_deref(), Some("wm-class"));
        assert!(carried.modified);
        assert_eq!(carried.status.as_deref(), Some("✔ Icon set, save to apply"));
    }

    #[test]
    fn refresh_does_not_copy_saved_or_unrelated_entries() {
        let fresh = draft("/apps/app.desktop", "on-disk", false);
        let saved = draft("/apps/app.desktop", "saved-but-cleared", false);
        let other = draft("/apps/other.desktop", "another-app", true);
        let carried = carry_over_edits(fresh, &[saved, other]);
        assert_eq!(carried.icon_value, "on-disk");
        assert!(!carried.modified);
    }

    #[test]
    fn saving_a_pwa_without_wm_class_adds_no_empty_key() {
        let p = entry_file("nowm", PWA, "[Desktop Entry]\nName=Chat\nIcon=chrome-abc-Default\n");
        let mut e = DesktopEntry::load(p.clone()).unwrap();
        e.icon_value = "chat".into();
        e.save().unwrap();
        let out = fs::read_to_string(&p).unwrap();
        assert!(out.contains("Icon=chat\n"));
        assert!(!out.contains("StartupWMClass"), "{out}");
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn a_cleared_wm_class_is_removed() {
        let p = entry_file("clear", PWA, "[Desktop Entry]\nName=Chat\nStartupWMClass=old\nIcon=x\n");
        let mut e = DesktopEntry::load(p.clone()).unwrap();
        e.startup_wm_class = Some(String::new());
        e.save().unwrap();
        assert!(!fs::read_to_string(&p).unwrap().contains("StartupWMClass"));
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn saving_keeps_an_executable_launcher_executable() {
        let p = entry_file(
            "executable",
            "app.desktop",
            "[Desktop Entry]\nName=App\nIcon=old\n",
        );
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        let mut e = DesktopEntry::load(p.clone()).unwrap();
        e.icon_value = "new".into();
        e.save().unwrap();
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(fs::read_to_string(&p).unwrap().contains("Icon=new"));
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn a_read_only_system_entry_is_saved_as_a_local_copy() {
        let home = std::env::temp_dir().join(format!("dim-home-{}", std::process::id()));
        let system = home.join("system");
        fs::create_dir_all(&system).unwrap();
        let p = system.join("app.desktop");
        fs::write(&p, "[Desktop Entry]\nName=App\nIcon=old\n").unwrap();

        let mut e = DesktopEntry::load(p.clone()).unwrap();
        e.icon_value = "new".into();
        let perms = fs::metadata(&system).unwrap().permissions();
        fs::set_permissions(&system, fs::Permissions::from_mode(0o555)).unwrap();
        let result = e.save_to_home(&home);
        fs::set_permissions(&system, perms).unwrap();

        let local = home.join(".local/share/applications/app.desktop");
        assert_eq!(result.unwrap(), SaveLocation::LocalCopy(local.clone()));
        assert_eq!(e.path, local);
        assert!(fs::read_to_string(&local).unwrap().contains("Icon=new"));
        assert!(fs::read_to_string(&p).unwrap().contains("Icon=old"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_local_launcher_is_not_given_a_second_local_copy() {
        let home = PathBuf::from("/home/someone");
        let p = home.join(".local/share/applications/app.desktop");
        assert_eq!(local_application_path(&home, &p), None);
        assert_eq!(
            local_application_path(&home, Path::new("/usr/share/applications/app.desktop")),
            Some(p)
        );
    }

    #[test]
    fn saving_leaves_no_temporary_files_behind() {
        let p = entry_file("clean", "app.desktop", "[Desktop Entry]\nName=App\nIcon=old\n");
        let mut e = DesktopEntry::load(p.clone()).unwrap();
        e.icon_value = "new".into();
        e.save().unwrap();
        let leftovers: Vec<_> = fs::read_dir(p.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "app.desktop")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn keys_with_spaces_are_read_and_replaced_not_duplicated() {
        let p = entry_file(
            "spaces",
            "app.desktop",
            "[Desktop Entry]\nName = App\nIcon = old\n\n[Desktop Action new]\nIcon=action\n",
        );
        let mut e = DesktopEntry::load(p.clone()).unwrap();
        assert_eq!((e.name.as_str(), e.icon_value.as_str()), ("App", "old"));
        e.icon_value = "new".into();
        e.save().unwrap();
        let out = fs::read_to_string(&p).unwrap();
        assert_eq!(out.matches("Icon=new").count(), 1, "{out}");
        assert!(out.contains("Icon=action"), "other sections are left alone: {out}");
        assert!(!out.contains("old"), "{out}");
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn saving_through_a_symlink_writes_the_target_and_keeps_the_link() {
        // GH #14: launchers are often symlinks into a dotfiles repo (GNU
        // stow and friends). The edit must reach the real file, and the link
        // must survive it instead of being replaced by a plain copy.
        let dir = std::env::temp_dir().join(format!("dim-link-{}", std::process::id()));
        let (dotfiles, apps) = (dir.join("dotfiles"), dir.join("apps"));
        fs::create_dir_all(&dotfiles).unwrap();
        fs::create_dir_all(&apps).unwrap();
        let target = dotfiles.join("app.desktop");
        fs::write(&target, "[Desktop Entry]\nName=App\nIcon=old\n").unwrap();
        let link = apps.join("app.desktop");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut e = DesktopEntry::load(link.clone()).unwrap();
        e.icon_value = "new".into();
        e.save().unwrap();

        assert!(
            fs::symlink_metadata(&link).unwrap().file_type().is_symlink(),
            "the launcher must still be a symlink after saving"
        );
        let out = fs::read_to_string(&target).unwrap();
        assert!(out.contains("Icon=new"), "the edit reached the real file: {out}");
        assert!(!out.contains("Icon=old"), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saving_a_local_symlink_to_an_unwritable_target_writes_a_local_copy() {
        // GH #16: a launcher in the user's own applications folder can be a
        // symlink to a file the user can't write, such as a system
        // launcher. Writing through the link then fails, and no shadow copy
        // can be created because the link already is the local file: the
        // save must fall back to a plain local copy written over the link.
        let dir = std::env::temp_dir().join(format!("dim-readonly-link-{}", std::process::id()));
        let home = dir.join("home");
        let system = dir.join("system");
        let apps = home.join(".local/share/applications");
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&system).unwrap();
        let target = system.join("app.desktop");
        fs::write(&target, "[Desktop Entry]\nName=App\nIcon=old\n").unwrap();
        let link = apps.join("app.desktop");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut e = DesktopEntry::load(link.clone()).unwrap();
        e.icon_value = "new".into();
        // A read-only file in a read-only folder, like a root-owned system
        // launcher.
        let perms = fs::metadata(&system).unwrap().permissions();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&system, fs::Permissions::from_mode(0o555)).unwrap();
        let result = e.save_to_home(&home);
        fs::set_permissions(&system, perms).unwrap();

        assert_eq!(result.unwrap(), SaveLocation::LocalCopy(link.clone()));
        assert_eq!(e.path, link);
        assert!(
            !fs::symlink_metadata(&link).unwrap().file_type().is_symlink(),
            "the link must be replaced by a plain local copy"
        );
        let out = fs::read_to_string(&link).unwrap();
        assert!(out.contains("Icon=new"), "the edit reached the local copy: {out}");
        assert!(
            fs::read_to_string(&target).unwrap().contains("Icon=old"),
            "the unwritable target must be untouched"
        );
        assert!(
            e.status.as_deref().unwrap().contains("local copy"),
            "the status line must say so: {:?}",
            e.status
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_through_a_symlink_keeps_the_targets_permissions() {
        let dir = std::env::temp_dir().join(format!("dim-link-perm-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.desktop");
        fs::write(&target, "Icon=old\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.join("link.desktop");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_atomic(&link, "Icon=new\n").unwrap();

        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        let out = fs::read_to_string(&target).unwrap();
        assert!(out.contains("Icon=new"), "{out}");
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o755);
        let _ = fs::remove_dir_all(&dir);
    }
}
