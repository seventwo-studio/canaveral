#![forbid(unsafe_code)]

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "embedded-dashboard")]
    if let Err(error) = embed::generate() {
        panic!("embedded-dashboard: {error}. Build dashboard/foundation or set CANAVERAL_DASHBOARD_DIST to its built directory");
    }
}

#[cfg(feature = "embedded-dashboard")]
#[path = "src/asset_types.rs"]
mod asset_types;

#[cfg(feature = "embedded-dashboard")]
mod embed {
    use crate::asset_types::{content_type, fingerprinted};
    use flate2::{write::GzEncoder, Compression};
    use sha2::{Digest, Sha256};
    use std::{
        env, fs,
        io::{self, Write},
        path::{Path, PathBuf},
    };

    pub fn generate() -> io::Result<()> {
        println!("cargo:rerun-if-env-changed=CANAVERAL_DASHBOARD_DIST");
        println!("cargo:rerun-if-changed=src/asset_types.rs");

        let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo manifest"));
        let directory = env::var_os("CANAVERAL_DASHBOARD_DIST")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("../../dashboard/foundation/dist"));
        let root = manifest.join(directory);
        println!("cargo:rerun-if-changed={}", root.display());
        if !root.join("index.html").is_file() {
            return Err(io::Error::other(format!(
                "{} is missing or does not contain index.html",
                root.display()
            )));
        }
        let root = root.canonicalize()?;
        let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
        let mut files = Vec::new();
        visit(&root, &root, &mut files)?;
        files.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));

        let mut table = fs::File::create(out.join("dashboard_assets.rs"))?;
        let mut digest = Sha256::new();
        writeln!(table, "pub(super) static ASSETS: &[EmbeddedAsset] = &[")?;
        for (index, (name, path)) in files.into_iter().enumerate() {
            let bytes = fs::read(&path)?;
            digest.update((name.len() as u64).to_be_bytes());
            digest.update(name.as_bytes());
            digest.update((bytes.len() as u64).to_be_bytes());
            digest.update(&bytes);

            let raw = out.join(format!("asset-{index}"));
            fs::write(&raw, &bytes)?;
            let etag = etag(&bytes);
            let mime = content_type(&name);
            let gzip = if mime.starts_with("text/")
                || matches!(mime, "application/json" | "image/svg+xml")
            {
                let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(&bytes)?;
                let encoded = encoder.finish()?;
                if encoded.len() < bytes.len() {
                    let path = out.join(format!("asset-{index}.gz"));
                    fs::write(&path, &encoded)?;
                    format!(
                        "Some(EmbeddedRepresentation {{ bytes: include_bytes!({:?}), etag: {:?} }})",
                        path.to_str().ok_or_else(non_utf8)?,
                        self::etag(&encoded),
                    )
                } else {
                    "None".to_owned()
                }
            } else {
                "None".to_owned()
            };
            writeln!(
                table,
                "EmbeddedAsset {{ path: {name:?}, content_type: {mime:?}, immutable: {}, identity: EmbeddedRepresentation {{ bytes: include_bytes!({:?}), etag: {etag:?} }}, gzip: {gzip} }},",
                fingerprinted(&name),
                raw.to_str().ok_or_else(non_utf8)?,
            )?;
        }
        writeln!(table, "];")?;
        writeln!(
            table,
            "pub(super) const DIGEST: &str = \"{:x}\";",
            digest.finalize()
        )?;
        Ok(())
    }

    fn etag(bytes: &[u8]) -> String {
        format!("\"sha256-{:x}\"", Sha256::digest(bytes))
    }

    fn visit(root: &Path, directory: &Path, files: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let component = entry.file_name();
            let component = component.to_str().ok_or_else(non_utf8)?;
            if component.starts_with('.') {
                continue;
            }
            if component.contains(['\\', '%']) || component.chars().any(char::is_control) {
                return Err(io::Error::other("invalid dashboard asset filename"));
            }
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                visit(root, &path, files)?;
            } else if kind.is_file() {
                let name = path
                    .strip_prefix(root)
                    .expect("asset path is inside the build directory")
                    .to_str()
                    .ok_or_else(non_utf8)?
                    .to_owned();
                files.push((name, path));
            } else {
                return Err(io::Error::other(format!(
                    "dashboard asset {} is not a regular file or directory",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    fn non_utf8() -> io::Error {
        io::Error::other("dashboard asset and build paths must be UTF-8")
    }
}
