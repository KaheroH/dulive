//! Nerd Font file-type icons. Glyphs follow nvim-web-devicons where it has one, so the
//! tree looks the same as the file explorer in Neovim.

use std::path::Path;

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
    (if expanded { FOLDER_OPEN } else { FOLDER_CLOSED }, Color::Blue)
}

/// Icon and colour for a file, by exact name first, then by extension.
pub fn file(path: &Path) -> (&'static str, Color) {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    match name.as_str() {
        "cargo.toml" | "cargo.lock" => return ("\u{e7a8}", Color::Rgb(222, 165, 132)),
        "flake.nix" | "flake.lock" => return ("\u{f313}", Color::Rgb(126, 186, 228)),
        ".gitignore" | ".gitattributes" | ".gitmodules" => return ("\u{e702}", Color::Rgb(241, 80, 47)),
        "dockerfile" | "containerfile" => return ("\u{f308}", Color::Rgb(56, 141, 199)),
        "makefile" | "justfile" => return ("\u{e779}", Color::Rgb(111, 128, 66)),
        "license" | "license.md" | "copying" => return ("\u{f0219}", Color::Yellow),
        _ => {}
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "rs" => ("\u{e7a8}", Color::Rgb(222, 165, 132)),
        "nix" => ("\u{f313}", Color::Rgb(126, 186, 228)),
        "go" => ("\u{e627}", Color::Rgb(0, 173, 216)),
        "c" => ("\u{e61e}", Color::Rgb(89, 158, 255)),
        "h" | "hpp" => ("\u{f0fd}", Color::Rgb(161, 132, 228)),
        "cpp" | "cc" | "cxx" => ("\u{e61d}", Color::Rgb(81, 154, 186)),
        "cs" | "csproj" | "sln" => ("\u{f031b}", Color::Rgb(89, 109, 189)),
        "py" => ("\u{e606}", Color::Rgb(255, 188, 3)),
        "js" | "mjs" | "cjs" => ("\u{e74e}", Color::Rgb(203, 203, 65)),
        "ts" | "mts" => ("\u{e628}", Color::Rgb(81, 154, 186)),
        "tsx" | "jsx" => ("\u{e7ba}", Color::Rgb(32, 192, 232)),
        "lua" => ("\u{e620}", Color::Rgb(81, 160, 207)),
        "html" | "htm" => ("\u{e736}", Color::Rgb(228, 79, 57)),
        "css" | "scss" => ("\u{e749}", Color::Rgb(66, 165, 245)),
        "json" | "jsonc" => ("\u{e60b}", Color::Rgb(203, 203, 65)),
        "toml" | "yaml" | "yml" | "ini" | "conf" | "cfg" => ("\u{e615}", Color::Rgb(109, 128, 134)),
        "md" | "markdown" => ("\u{e609}", Color::White),
        "txt" | "log" => ("\u{f15c}", Color::Gray),
        "sh" | "bash" | "zsh" | "fish" | "nu" => ("\u{f489}", Color::Rgb(137, 224, 81)),
        "lock" => ("\u{f023}", Color::Rgb(187, 187, 187)),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" => ("\u{f1c5}", Color::Rgb(160, 116, 196)),
        "mp4" | "mkv" | "webm" | "mov" | "avi" => ("\u{f1c8}", Color::Rgb(253, 151, 31)),
        "mp3" | "flac" | "wav" | "ogg" | "opus" => ("\u{f1c7}", Color::Rgb(102, 217, 239)),
        "zip" | "tar" | "gz" | "xz" | "zst" | "bz2" | "7z" | "rar" => ("\u{f1c6}", Color::Rgb(236, 168, 66)),
        "pdf" => ("\u{f1c1}", Color::Rgb(180, 11, 11)),
        "o" | "a" | "so" | "rlib" | "rmeta" | "bin" | "exe" | "dll" | "wasm" => ("\u{f471}", Color::Rgb(158, 158, 158)),
        "db" | "sqlite" | "sql" | "parquet" => ("\u{f1c0}", Color::Rgb(218, 218, 218)),
        _ => ("\u{f15b}", Color::Gray),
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
