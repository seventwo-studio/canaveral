use crate::{spec, Error};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct Descriptor {
    digest: String,
    size: u64,
    #[serde(default)]
    urls: Vec<String>,
    platform: Option<Platform>,
    #[serde(rename = "mediaType")]
    media_type: Option<String>,
}

#[derive(Deserialize)]
struct Platform {
    os: String,
    architecture: String,
}

#[derive(Deserialize)]
struct Document {
    config: Option<Descriptor>,
    manifests: Option<Vec<Descriptor>>,
    layers: Option<Vec<Descriptor>>,
}

pub(crate) enum ImageDocument {
    Manifest(String),
    Layers {
        compressed_bytes: u64,
        layers: Vec<Layer>,
    },
}

pub(crate) struct Layer {
    pub(crate) digest: String,
    pub(crate) size: u64,
    pub(crate) gzip: bool,
}

pub(super) fn image_document(
    bytes: &[u8],
    digest: &str,
    max_bytes: u64,
) -> Result<ImageDocument, Error> {
    if format!("sha256:{:x}", Sha256::digest(bytes)) != digest {
        return Err(Error::EngineUnavailable);
    }
    let document: Document = serde_json::from_slice(bytes).map_err(|_| Error::EngineUnavailable)?;
    let checked = |descriptor: &Descriptor| {
        if !descriptor.urls.is_empty()
            || !descriptor
                .digest
                .strip_prefix("sha256:")
                .is_some_and(spec::valid_hash)
            || descriptor.size == 0
            || descriptor.size > max_bytes
        {
            Err(Error::EngineUnavailable)
        } else {
            Ok(descriptor.size)
        }
    };
    match (document.manifests, document.config, document.layers) {
        (Some(manifests), None, None) => {
            let architecture = match std::env::consts::ARCH {
                "x86_64" => "amd64",
                "aarch64" => "arm64",
                _ => return Err(Error::EngineUnavailable),
            };
            let mut matching = manifests.into_iter().filter(|desc| {
                desc.platform.as_ref().is_some_and(|platform| {
                    platform.os == "linux" && platform.architecture == architecture
                })
            });
            let desc = matching.next().ok_or(Error::EngineUnavailable)?;
            checked(&desc)?;
            if matching.next().is_some() {
                return Err(Error::EngineUnavailable);
            }
            Ok(ImageDocument::Manifest(desc.digest))
        }
        (None, Some(config), Some(layers)) if (1..=64).contains(&layers.len()) => {
            let mut size = checked(&config)?;
            let mut selected = Vec::new();
            for layer in layers {
                size = size
                    .checked_add(checked(&layer)?)
                    .ok_or(Error::EngineUnavailable)?;
                let gzip = match layer.media_type.as_deref() {
                    Some("application/vnd.oci.image.layer.v1.tar") => false,
                    Some(
                        "application/vnd.oci.image.layer.v1.tar+gzip"
                        | "application/vnd.docker.image.rootfs.diff.tar.gzip",
                    ) => true,
                    _ => return Err(Error::EngineUnavailable),
                };
                selected.push(Layer {
                    digest: layer.digest,
                    size: layer.size,
                    gzip,
                });
            }
            if size > max_bytes {
                return Err(Error::EngineUnavailable);
            }
            Ok(ImageDocument::Layers {
                compressed_bytes: size,
                layers: selected,
            })
        }
        _ => Err(Error::EngineUnavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn manifest_budget_checks_digest_size_and_external_layers() {
        let config = json!({"size": 20, "digest": format!("sha256:{}", "a".repeat(64))});
        let layer = json!({"size": 80, "digest": format!("sha256:{}", "b".repeat(64)),
            "mediaType":"application/vnd.oci.image.layer.v1.tar+gzip"});
        let payload = json!({"config":config, "layers":[layer]});
        let bytes = serde_json::to_vec(&payload).unwrap();
        let digest = format!("sha256:{:x}", Sha256::digest(&bytes));
        let Ok(ImageDocument::Layers {
            compressed_bytes,
            layers,
        }) = image_document(&bytes, &digest, 100)
        else {
            panic!("expected checked layers")
        };
        assert_eq!(compressed_bytes, 100);
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].digest, layer["digest"]);
        assert_eq!(layers[0].size, 80);
        assert!(layers[0].gzip);
        assert!(image_document(&bytes, &digest, 99).is_err());
        assert!(image_document(&bytes, "sha256:bad", 200).is_err());
        let mut external = payload;
        external["layers"][0]["urls"] = json!(["https://example.invalid/layer"]);
        let bytes = serde_json::to_vec(&external).unwrap();
        assert!(
            image_document(&bytes, &format!("sha256:{:x}", Sha256::digest(&bytes)), 200).is_err()
        );
    }

    #[test]
    fn image_index_selects_the_local_linux_architecture() {
        let architecture = match std::env::consts::ARCH {
            "aarch64" => "arm64",
            "x86_64" => "amd64",
            other => panic!("unsupported test platform {other}"),
        };
        let member = json!({"size": 80, "digest": format!("sha256:{}", "b".repeat(64)),
            "platform":{"os":"linux","architecture":architecture}});
        let index = json!({"manifests":[member.clone()]});
        let bytes = serde_json::to_vec(&index).unwrap();
        let digest = format!("sha256:{:x}", Sha256::digest(&bytes));
        let Ok(ImageDocument::Manifest(selected)) = image_document(&bytes, &digest, 100) else {
            panic!("expected local Linux manifest");
        };
        assert_eq!(selected, member["digest"]);
        let duplicate = serde_json::to_vec(&json!({"manifests":[member.clone(),member]})).unwrap();
        assert!(image_document(
            &duplicate,
            &format!("sha256:{:x}", Sha256::digest(&duplicate)),
            100
        )
        .is_err());
    }
}
