//! Nerd Font file-type icons. Glyphs follow nvim-web-devicons where it has one, so the
//! tree looks the same as the file explorer in Neovim.
//!
//! Colours come from the active theme (KaheroH/palette). Each type takes the theme accent
//! (base16 0x08–0x0F) nearest in hue to its usual brand colour, and greys take the muted/subtle/fg
//! roles by lightness, so icons follow theme switches. Several types share a hue as a result.

use std::path::Path;

use palette::tui as p;
use ratatui::style::Color;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum IconSet {
    /// Nerd Font glyphs (needs a patched font).
    Nerd,
    /// No icons, folders get ▸/▾ markers instead.
    None,
}

const FOLDER_CLOSED: &str = "\u{f07b}";
const FOLDER_OPEN: &str = "\u{f07c}";

pub fn folder(expanded: bool) -> (&'static str, Color) {
    (if expanded { FOLDER_OPEN } else { FOLDER_CLOSED }, p::base(0xD))
}

/// Icon and colour for a file, by exact name first, then by extension.
pub fn file(path: &Path) -> (&'static str, Color) {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    match name.as_str() {
        "cargo.toml" | "cargo.lock" => return ("\u{e7a8}", p::base(0x9)),
        "flake.nix" | "flake.lock" => return ("\u{f313}", p::base(0xD)),
        ".gitignore" | ".gitattributes" | ".gitmodules" => return ("\u{e702}", p::base(0x9)),
        "dockerfile" | "containerfile" => return ("\u{f308}", p::base(0xD)),
        "makefile" | "justfile" => return ("\u{e779}", p::base(0xA)),
        "license" | "license.md" | "copying" => return ("\u{f0219}", p::base(0xA)),
        _ => {}
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "rs" => ("\u{e7a8}", p::base(0x9)),
        "nix" => ("\u{f313}", p::base(0xD)),
        "go" => ("\u{e627}", p::base(0xC)),
        "c" => ("\u{e61e}", p::base(0xD)),
        "h" | "hpp" => ("\u{f0fd}", p::base(0xE)),
        "cpp" | "cc" | "cxx" => ("\u{e61d}", p::base(0xD)),
        "cs" | "csproj" | "sln" => ("\u{f031b}", p::base(0xD)),
        "py" => ("\u{e606}", p::base(0xA)),
        "js" | "mjs" | "cjs" => ("\u{e74e}", p::base(0xA)),
        "ts" | "mts" => ("\u{e628}", p::base(0xD)),
        "tsx" | "jsx" => ("\u{e7ba}", p::base(0xC)),
        "lua" => ("\u{e620}", p::base(0xD)),
        "html" | "htm" => ("\u{e736}", p::base(0x9)),
        "css" | "scss" => ("\u{e749}", p::base(0xD)),
        "json" | "jsonc" => ("\u{e60b}", p::base(0xA)),
        "toml" | "yaml" | "yml" | "ini" | "conf" | "cfg" => ("\u{e615}", p::muted()),
        "md" | "markdown" => ("\u{e609}", p::fg()),
        "txt" | "log" => ("\u{f15c}", p::subtle()),
        "sh" | "bash" | "zsh" | "fish" | "nu" => ("\u{f489}", p::base(0xB)),
        "lock" => ("\u{f023}", p::subtle()),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" => ("\u{f1c5}", p::base(0xE)),
        "mp4" | "mkv" | "webm" | "mov" | "avi" => ("\u{f1c8}", p::base(0xA)),
        "mp3" | "flac" | "wav" | "ogg" | "opus" => ("\u{f1c7}", p::base(0xC)),
        "zip" | "tar" | "gz" | "xz" | "zst" | "bz2" | "7z" | "rar" => ("\u{f1c6}", p::base(0xA)),
        "pdf" => ("\u{f1c1}", p::base(0x8)),
        "o" | "a" | "so" | "rlib" | "rmeta" | "bin" | "exe" | "dll" | "wasm" => ("\u{f471}", p::subtle()),
        "db" | "sqlite" | "sql" | "parquet" => ("\u{f1c0}", p::fg()),
        _ => ("\u{f15b}", p::subtle()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_names_beat_extensions() {
        assert_eq!(file(Path::new("/x/flake.lock")).0, "\u{f313}");
        assert_eq!(file(Path::new("/x/other.lock")).0, "\u{f023}");
        assert_eq!(file(Path::new("/x/main.RS")).0, "\u{e7a8}", "matching is case-insensitive");
        assert_eq!(file(Path::new("/x/noext")).0, "\u{f15b}");
    }
}
