extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    fn getpid() -> i32;
}
fn instructions() -> u64 {
    let mut b = [0u64; 64];
    let r = unsafe { proc_pid_rusage(getpid(), 4, b.as_mut_ptr()) };
    assert_eq!(r, 0);
    b[2 + 29]
}
fn titles() -> Vec<String> {
    (1..=2000u64)
        .map(|g| (1..=8u64).map(|i| if (g + i) % 10 == 0 { "apple".to_string() } else { format!("w{}", (g * 7 + i * 13) % 997) }).collect::<Vec<_>>().join(" "))
        .filter(|t| t.contains("apple"))
        .collect()
}
