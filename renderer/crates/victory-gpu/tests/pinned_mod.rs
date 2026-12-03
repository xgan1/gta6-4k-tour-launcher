//! `load_pinned_mod` loads a DLL only when its SHA-256 is the pinned one, and holds the file
//! (share-read only) from the hash to the load. A process of its own: the load is for good.
#![cfg(windows)]

use victory_gpu::streamline::{PinnedModError, load_pinned_mod, loaded_module_path, sha256_hex};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Whether this process has a module of that name loaded.
fn is_loaded(name: &str) -> bool {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    // SAFETY: a NUL-terminated module name.
    !unsafe { GetModuleHandleW(wide(name).as_ptr()) }.is_null()
}

#[test]
fn wrong_hash_is_refused_and_right_hash_loads() {
    let dir = tempfile::tempdir().unwrap();
    let name = "victory-pin-test.dll";
    let dll = dir.path().join(name);
    // Any loadable DLL will do.
    std::fs::copy(r"C:\Windows\System32\version.dll", &dll).unwrap();
    let right = sha256_hex(&std::fs::read(&dll).unwrap()).unwrap();

    // A hash that is not the file's: refused, and nothing was loaded.
    let wrong = "0".repeat(64);
    match load_pinned_mod("pin test", &dll, &wrong) {
        Err(PinnedModError::Mismatch { found }) => assert_eq!(found, right),
        other => panic!("expected a mismatch, got {other:?}"),
    }
    assert!(!is_loaded(name), "a refused file must not be loaded");

    // The file's own hash, in lower case: loaded, from that path.
    load_pinned_mod("pin test", &dll, &right.to_ascii_lowercase()).expect("the pinned file loads");
    assert!(is_loaded(name));
    assert!(loaded_module_path(name).is_some());
}

#[test]
fn missing_file_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("none.dll");
    assert!(matches!(load_pinned_mod("pin test", &gone, &"0".repeat(64)), Err(PinnedModError::Unreadable(_))));
}

#[test]
fn junction_is_resolved_to_the_hashed_file() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let name = "victory-pin-junction.dll";
    std::fs::copy(r"C:\Windows\System32\version.dll", real.join(name)).unwrap();
    let right = sha256_hex(&std::fs::read(real.join(name)).unwrap()).unwrap();
    // A junction to that folder; the load goes in through it.
    let link = dir.path().join("link");
    let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&real).output().unwrap();
    assert!(made.status.success(), "mklink /J failed");
    load_pinned_mod("pin test", &link.join(name), &right).expect("loads through the junction");
    // The module is the target's file, not the junction's spelling.
    let got = loaded_module_path(name).expect("loaded");
    let want = std::fs::canonicalize(real.join(name)).unwrap();
    let want = want.to_string_lossy().trim_start_matches(r"\?\").to_ascii_lowercase();
    assert_eq!(got.to_string_lossy().to_ascii_lowercase(), want);
}

#[test]
fn extensionless_copy_does_not_load_the_dll_of_the_same_stem() {
    let dir = tempfile::tempdir().unwrap();
    let stem = "victory-pin-noext";
    let genuine = r"C:\Windows\System32\version.dll";
    // The pinned file, renamed without an extension, beside a different `.dll` of that stem.
    std::fs::copy(genuine, dir.path().join(stem)).unwrap();
    std::fs::copy(r"C:\Windows\System32\kernel32.dll", dir.path().join(format!("{stem}.dll"))).unwrap();
    let right = sha256_hex(&std::fs::read(genuine).unwrap()).unwrap();
    let res = load_pinned_mod("pin test", &dir.path().join(stem), &right);
    assert!(matches!(res, Err(PinnedModError::Unreadable(_))), "got {res:?}");
    assert!(!is_loaded(&format!("{stem}.dll")), "the other file must not be loaded");
}
