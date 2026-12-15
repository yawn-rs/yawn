#[cfg(target_os = "linux")]
pub fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1).and_then(|p| p.parse::<u64>().ok()))
        .map_or(0, |pages| pages * 4)
}

#[cfg(not(target_os = "linux"))]
pub fn rss_kb() -> u64 {
    0
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn release() -> (u64, u64) {
    let before = rss_kb();
    unsafe {
        libc::malloc_trim(0);
    }
    (before, rss_kb())
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn release() -> (u64, u64) {
    (0, 0)
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn tune() {
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 256 * 1024);
    }
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3));
            unsafe {
                libc::malloc_trim(0);
            }
        }
    });
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn tune() {}
