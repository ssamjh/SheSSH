//! Gives the .exe its icon and details. Antivirus programs trust files without them less.

use std::env::var;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    // The GNU tools fail when the folder has a space in its path. Releases use Microsoft's.
    if var("CARGO_CFG_TARGET_ENV").unwrap() == "gnu" && var("CARGO_MANIFEST_DIR").unwrap().contains(' ') {
        println!("cargo:warning=No icon, because the project's folder has a space in its path");
        return;
    }
    let mut exe = winresource::WindowsResource::new();
    exe.set_icon("assets/icon.ico");
    exe.set("ProductName", "SheSSH");
    exe.set("FileDescription", "SheSSH"); // the name Task Manager shows
    exe.set("CompanyName", "ssamjh");
    exe.set("LegalCopyright", "ssamjh");
    exe.set("OriginalFilename", "shessh.exe");
    exe.compile().expect("couldn't add the icon and details");
}
