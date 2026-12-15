use island_script::package;
use std::{fs, process::Command};

#[test]
fn verify_outputs_only_the_signed_filename_for_compatible_packages() {
    let dir = std::env::temp_dir().join(format!("Island verify {}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let source = dir.join("probe.lua");
    let file = dir.join("任意文件名.ISLAND");
    let verify = |bytes: &[u8], success| {
        fs::write(&file, bytes).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_island-cli"))
            .arg("verify")
            .arg(&file)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), success, "{out:?}");
        if success {
            assert_eq!(out.stdout, b"my-probe-1.2.3.island\n");
            assert!(out.stderr.is_empty());
        } else {
            assert!(out.stdout.is_empty() && !out.stderr.is_empty());
        }
    };
    for (api, seed) in [("1", 4), ("1", 5), ("2", 4), ("1\n@min_host 99.0.0", 4)] {
        fs::write(&source, format!("--[[\n==IslandPlugin==\n@id my-probe\n@name 示例\n@version 1.2.3\n@api {api}\n==/IslandPlugin==\n]]\nerror('不可执行')")).unwrap();
        let bytes = package::pack(&source, &[seed; 32], |_| unreachable!()).unwrap();
        verify(&bytes, api == "1");
        verify(&bytes[..bytes.len() / 2], false);
    }
    fs::remove_dir_all(dir).unwrap();
}
