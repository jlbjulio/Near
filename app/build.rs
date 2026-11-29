use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};
fn main() {
    println!("cargo:rerun-if-changed=../assets/near.ico");
    println!("cargo:rerun-if-changed=app.manifest");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    embed_assets(&out);
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("..");
    let rc = out.join("near.rc");
    let res = out.join("near.res");
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let numeric_version = format!(
        "{},{},{},0",
        env::var("CARGO_PKG_VERSION_MAJOR").unwrap(),
        env::var("CARGO_PKG_VERSION_MINOR").unwrap(),
        env::var("CARGO_PKG_VERSION_PATCH").unwrap()
    );
    let path = |p: &str| root.join(p).display().to_string().replace('\\', "\\\\");
    std::fs::write(&rc, format!("1 ICON \"{}\"\n1 24 \"{}\"\n1 VERSIONINFO\nFILEVERSION {numeric_version}\nPRODUCTVERSION {numeric_version}\nFILETYPE 1\nBEGIN\n BLOCK \"StringFileInfo\"\n BEGIN\n BLOCK \"040904b0\"\n BEGIN\n VALUE \"CompanyName\", \"Near\"\n VALUE \"FileDescription\", \"Near - AirPods for Windows\"\n VALUE \"InternalName\", \"Near\"\n VALUE \"LegalCopyright\", \"Copyright (C) Near contributors. GPL-3.0\"\n VALUE \"OriginalFilename\", \"Near.exe\"\n VALUE \"ProductName\", \"Near\"\n VALUE \"FileVersion\", \"{version}\"\n VALUE \"ProductVersion\", \"{version}\"\n END\n END\n BLOCK \"VarFileInfo\"\n BEGIN\n VALUE \"Translation\", 0x409, 1200\n END\nEND", path("assets/near.ico"), path("app/app.manifest"))).unwrap();
    let status = Command::new(rc_exe())
        .arg("/nologo")
        .arg(format!("/fo{}", res.display()))
        .arg(&rc)
        .status()
        .expect("Windows SDK rc.exe must be on PATH");
    assert!(status.success(), "Resource compilation failed");
    println!("cargo:rustc-link-arg={}", res.display());
}

/// rc.exe from PATH (a Developer shell), else the newest x64 one in the Windows 10/11 SDK.
fn rc_exe() -> PathBuf {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return "rc.exe".into();
    }
    let bin = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&bin)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().join(r"x64\rc.exe"))
        .filter(|p| p.exists())
        .collect();
    found.sort();
    found.pop().unwrap_or_else(|| "rc.exe".into())
}

/// Single-file app: the web UI (ui/build.mjs output in app/web) and the locales go into the exe as
/// `&[(relative path with '/', bytes)]` tables, web_assets.rs (`WEB`) and locale_assets.rs (`LOCALES`).
fn embed_assets(out: &Path) {
    let app = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    for (dir, table, file) in [("web", "WEB", "web_assets.rs"), ("locales", "LOCALES", "locale_assets.rs")] {
        let root = app.join(dir);
        println!("cargo:rerun-if-changed={}", root.display());
        assert!(
            root.is_dir(),
            "{} is missing: run `npm ci` and `npm run build` in ui/ first",
            root.display()
        );
        let mut files = Vec::new();
        collect(&root, &root, &mut files);
        files.sort();
        let mut code = format!("pub static {table}: &[(&str, &[u8])] = &[\n");
        for (name, path) in files {
            code += &format!("    ({name:?}, include_bytes!({:?})),\n", path.display().to_string());
        }
        code += "];\n";
        std::fs::write(out.join(file), code).unwrap();
    }
}

fn collect(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(root, &path, files);
        } else {
            let name = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            files.push((name, path));
        }
    }
}
