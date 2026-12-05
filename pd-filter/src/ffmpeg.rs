//! The ffmpeg program that decodes videos (custom startup intros, Steam trailers). Zest runs it as a separate program and reads plain pictures
//! and samples from it.
use crate::net::{Cancel, Http};
use std::path::{Path, PathBuf};

const SOURCE: &str = include_str!("../../package/ffmpeg/source.env");
const PINNED: &str = include_str!("../../package/ffmpeg/pinned.txt");

/// File name of the ffmpeg that ships with Zest.
pub fn program_name() -> &'static str { if cfg!(windows) { "zest-ffmpeg.exe" } else { "zest-ffmpeg" } }

/// In order: `ZEST_FFMPEG`, the one beside Zest's program file, the one Zest fetched into its data folder, an `ffmpeg` installed on the system.
pub fn find(root: &Path) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("ZEST_FFMPEG").filter(|p| !p.is_empty()) { return Some(PathBuf::from(p)); }
    let beside = std::env::current_exe().ok().and_then(|e| e.canonicalize().ok()).map(|e| e.with_file_name(program_name()));
    if let Some(p) = beside.into_iter().chain([fetched(root)]).find(|p| p.is_file()) { return Some(p); }
    let system = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|d| d.join(system)).find(|p| p.is_file()))
}

/// Where a copy fetched by Zest itself is kept (an update made by an older version does not bring ffmpeg along).
pub fn fetched(root: &Path) -> PathBuf { root.join("bin").join(program_name()) }

fn setting(key: &str) -> &'static str { SOURCE.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).unwrap_or("").trim() }
/// This system's program in an ffmpeg release (.github/workflows/ffmpeg.yml), if one is built for it.
fn asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("zest-ffmpeg-linux-x86_64"),
        ("windows", "x86_64") => Some("zest-ffmpeg-windows-x86_64.exe"),
        ("macos", _) => Some("zest-ffmpeg-macos-universal"),
        _ => None,
    }
}
fn pinned_sum<'a>(list: &'a str, asset: &str) -> Option<&'a str> {
    list.lines().filter(|l| !l.starts_with('#')).find_map(|l| { let mut w = l.split_whitespace(); let sum = w.next()?; (w.next()?.trim_start_matches('*') == asset).then_some(sum) })
}
fn sha256(file: &Path) -> Option<String> {
    let bytes = std::fs::read(file).ok()?;
    Some(hex(&bytes))
}
fn hex(bytes: &[u8]) -> String { ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect() }

/// Downloads Zest's ffmpeg into the data folder when none came with the program: an update made by an older version swaps only the files that
/// version knew. Only the exact file this build was pinned to is accepted. Ok(true) = fetched now.
pub fn fetch_if_missing(http: &dyn Http, root: &Path) -> Result<bool, String> {
    let beside = std::env::current_exe().ok().and_then(|e| e.canonicalize().ok()).map(|e| e.with_file_name(program_name()));
    if beside.map_or(false, |p| p.is_file()) { return Ok(false); }
    let Some((asset, want)) = asset().and_then(|a| Some((a, pinned_sum(PINNED, a)?))) else { return Ok(false) };
    let url = format!("https://github.com/RobbyRatpoison/Zest/releases/download/ffmpeg-{}-{}/{asset}", setting("FFMPEG_VERSION"), setting("ZEST_BUILD"));
    fetch(http, &url, want, &fetched(root))
}

fn fetch(http: &dyn Http, url: &str, want: &str, dest: &Path) -> Result<bool, String> {
    if sha256(dest).as_deref() == Some(want) { return Ok(false); }
    let dir = dest.parent().ok_or("bad destination")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let part = dest.with_extension("part");
    let got = crate::sources::folder::download(http, url, &part, &Cancel::new(), &mut |_, _| {});
    let checked = got.and_then(|_| if sha256(&part).as_deref() == Some(want) { Ok(()) } else { Err("the download does not match its checksum".to_string()) });
    if let Err(e) = checked { let _ = std::fs::remove_file(&part); return Err(e); }
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755)); }
    let _ = std::fs::remove_file(dest);
    std::fs::rename(&part, dest).map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{NetError, Response};
    struct Serve(&'static [u8]);
    impl Http for Serve {
        fn get(&self, _: &str, _: &[(&str, &str)], _: std::time::Duration) -> Result<Response, NetError> { Err(NetError("no".into())) }
        fn get_stream(&self, _: &str, _: &[(&str, &str)], head: &mut dyn FnMut(u16, Option<u64>) -> bool, chunk: &mut dyn FnMut(&[u8]) -> bool) -> Result<(), NetError> {
            if head(200, Some(self.0.len() as u64)) { chunk(self.0); }
            Ok(())
        }
    }

    #[test]
    fn the_pinned_files_are_read() {
        assert!(!setting("FFMPEG_VERSION").is_empty() && !setting("ZEST_BUILD").is_empty());
        let list = "# note\nabc  zest-ffmpeg-linux-x86_64\ndef *zest-ffmpeg-windows-x86_64.exe\n";
        assert_eq!(pinned_sum(list, "zest-ffmpeg-linux-x86_64"), Some("abc"));
        assert_eq!(pinned_sum(list, "zest-ffmpeg-windows-x86_64.exe"), Some("def"));
        assert_eq!(pinned_sum(list, "zest-ffmpeg-macos-universal"), None);
    }

    #[test]
    fn only_the_pinned_download_is_kept() {
        let d = std::env::temp_dir().join(format!("zest_ffmpeg_{}", std::process::id()));
        let dest = fetched(&d);
        let _ = std::fs::remove_file(&dest);
        let want = hex(b"player");
        assert!(fetch(&Serve(b"something else"), "u", &want, &dest).is_err());
        assert!(!dest.exists() && !dest.with_extension("part").exists());
        assert_eq!(fetch(&Serve(b"player"), "u", &want, &dest), Ok(true));
        assert_eq!(fetch(&Serve(b"unused"), "u", &want, &dest), Ok(false), "already there");
    }
}
