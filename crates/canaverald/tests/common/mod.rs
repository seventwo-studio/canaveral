use std::path::{Path, PathBuf};

pub fn client_binary() -> PathBuf {
    let binary = Path::new(env!("CARGO_BIN_EXE_canaverald")).with_file_name("canaveral");
    assert!(
        binary.is_file(),
        "Canaveral API client binary missing at {}. Run cargo test -p canaverald -p canaveral-cli --locked or build canaveral-cli in the same profile and target directory.",
        binary.display()
    );
    binary
}
