#![cfg(feature = "cli")]

use std::process::Command;

fn piped_output(format: &str) -> Vec<u8> {
    let output = Command::new(env!("CARGO_BIN_EXE_mplc"))
        .args(["parse", "tests/examples/align-rate.mpl", "--format", format])
        .output()
        .expect("run mplc");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn piped_json_is_valid() {
    serde_json::from_slice::<serde_json::Value>(&piped_output("json")).expect("valid JSON");
}

#[test]
fn piped_ron_is_valid() {
    ron::de::from_bytes::<ron::Value>(&piped_output("ron")).expect("valid RON");
}
