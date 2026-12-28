fn main() {
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    compile_error!("qalttab only supports Linux and macOS");
}
