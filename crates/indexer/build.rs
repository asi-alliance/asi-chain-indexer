use std::{env, path::PathBuf, process::Command};

fn main() {
    let source = PathBuf::from("../../protos/uint256");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
    let protoc = env::var_os("PROTOC").unwrap_or_else(|| "protoc".into());
    println!("cargo:rerun-if-env-changed=PROTOC");
    println!("cargo:rerun-if-env-changed=PROTOC_INCLUDE");
    println!("cargo:rerun-if-changed={}", source.display());

    let mut command = Command::new(protoc);
    command.arg(format!("--proto_path={}", source.display()));
    if let Some(include) = env::var_os("PROTOC_INCLUDE") {
        command.arg(format!("--proto_path={}", PathBuf::from(include).display()));
    }
    let status = command
        .arg("--include_imports")
        .arg(format!(
            "--descriptor_set_out={}",
            output.join("uint256.pb").display()
        ))
        .arg(source.join("DeployServiceV1.proto"))
        .status()
        .expect("run protoc to compile the uint256 node schema");
    assert!(status.success(), "protoc failed on the uint256 node schema");
}
