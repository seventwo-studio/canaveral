use std::path::{Path, PathBuf};

pub fn client_binary() -> PathBuf {
    let binary = Path::new(env!("CARGO_BIN_EXE_canaverald")).with_file_name("canaveral");
    assert!(
        binary.is_file(),
        "run cargo build -p canaveral-cli --locked in the same profile and target directory first"
    );
    binary
}
