// Embeds the app icon as a Win32 resource so the built .exe (taskbar, alt-tab,
// File Explorer) shows it even before eframe sets the runtime window icon.
// No-op on non-Windows targets.
fn main() {
    #[cfg(target_os = "windows")]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("LegalCopyright", "© 2026 Guillaume Couturier");
        res.compile().expect("failed to embed Windows icon resource");
    }
}
