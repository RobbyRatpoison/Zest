//! What the machine has to spare: Zest keeps fewer decoded covers on a machine with less memory (the Steam Deck, 16 GB laptops),
//! where a game started from it wants that memory more. What is on screen, and what is about to be, is kept either way.

/// The machine's installed memory in bytes, when the system says.
pub fn total_ram() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let t = std::fs::read_to_string("/proc/meminfo").ok()?;
        let kb: u64 = t.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.trim().trim_end_matches("kB").trim().parse().ok()?;
        Some(kb * 1024)
    }
    #[cfg(target_os = "macos")]
    {
        let mut v: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        let r = unsafe { libc::sysctlbyname(c"hw.memsize".as_ptr(), &mut v as *mut u64 as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) };
        (r == 0 && v > 0).then_some(v)
    }
    #[cfg(windows)]
    {
        #[repr(C)]
        struct MemoryStatusEx { length: u32, load: u32, total_phys: u64, avail_phys: u64, total_page: u64, avail_page: u64, total_virtual: u64, avail_virtual: u64, avail_extended: u64 }
        #[link(name = "kernel32")]
        extern "system" { fn GlobalMemoryStatusEx(buf: *mut MemoryStatusEx) -> i32; }
        let mut m = MemoryStatusEx { length: std::mem::size_of::<MemoryStatusEx>() as u32, load: 0, total_phys: 0, avail_phys: 0, total_page: 0, avail_page: 0, total_virtual: 0, avail_virtual: 0, avail_extended: 0 };
        let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
        (ok && m.total_phys > 0).then_some(m.total_phys)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    { None }
}

/// True on a machine with 16 GB or less (they report a little under their size; the Deck says about 14.5 GB). Unknown counts as lean.
/// `ZEST_MEMORY=lean` or `roomy` decides instead (a test hook).
pub fn lean() -> bool {
    static LEAN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LEAN.get_or_init(|| match std::env::var("ZEST_MEMORY").as_deref() {
        Ok("lean") => true,
        Ok("roomy") => false,
        _ => total_ram().map_or(true, |b| b < 20 << 30),
    })
}

/// How many decoded Library covers to keep beyond the prefetch window.
pub fn cover_keep() -> grid_core::Keep { if lean() { grid_core::Keep::LEAN } else { grid_core::Keep::ROOMY } }
