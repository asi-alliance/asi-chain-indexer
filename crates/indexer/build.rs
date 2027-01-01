use std::{env, path::PathBuf, process::Command};

fn main() {
    let protos = PathBuf::from("../../protos");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
    let protoc = env::var_os("PROTOC").unwrap_or_else(|| "protoc".into());
    println!("cargo:rerun-if-env-changed=PROTOC");
    println!("cargo:rerun-if-env-changed=PROTOC_INCLUDE");
    println!("cargo:rerun-if-changed={}", protos.display());
    for (profile, source) in [
        ("classic", protos.clone()),
        ("uint256", protos.join("uint256")),
        ("cost-accounted-rho", protos.join("cost-accounted-rho")),
        ("ca-canary", protos.join("ca-canary")),
    ] {
        // The packages have the same names but different field numbers and wire
        // types. Compile each closure separately, including imported descriptors.
        let mut command = Command::new(&protoc);
        command.arg(format!("--proto_path={}", source.display()));
        if let Some(include) = env::var_os("PROTOC_INCLUDE") {
            command.arg(format!("--proto_path={}", PathBuf::from(include).display()));
        }
        let status = command
            .arg("--include_imports")
            .arg(format!(
                "--descriptor_set_out={}",
                output.join(format!("{profile}.pb")).display()
            ))
            .arg(source.join("DeployServiceV1.proto"))
            .status()
            .expect("run protoc to compile the Indexer node profiles");
        assert!(status.success(), "protoc failed on {profile} node schema");
    }
}
