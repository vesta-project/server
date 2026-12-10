use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=VESTA_BUILD_SANDBOX_HELPER");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("sandbox-helper");
    if let Some(path) = env::var_os("VESTA_BUILD_SANDBOX_HELPER") {
        assert_eq!(
            env::var("TARGET").as_deref(),
            Ok("x86_64-unknown-linux-gnu")
        );
        let path = PathBuf::from(path);
        assert!(
            path.is_absolute(),
            "expected an absolute sandbox helper build path"
        );
        println!("cargo:rerun-if-changed={}", path.display());
        let bytes = fs::read(path).expect("read the pinned sandbox helper build output");
        assert!(bytes.starts_with(b"\x7fELF\x02\x01") && bytes.get(18..20) == Some(&[62, 0]));
        fs::write(output, bytes).expect("record the pinned sandbox helper");
    } else {
        fs::write(output, []).expect("record disabled sandbox helper admission");
    }
}
