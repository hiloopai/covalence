use covalence_lib_cid::{Cid64, Fact, Format, Sha256};
use covalence_oci_spec::{
    Algorithm, Digest, Error, ImageReference, Index, Manifest, Name, Reference, Tag, media_type,
};
use serde_json::{Value, json};

const HELLO_SHA256: &str =
    "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

#[test]
fn digests_follow_the_grammar() {
    for valid in [
        HELLO_SHA256,
        "multihash+base58:QmRZxt2b1FVZPNqd8hsiykDL3TdBDeTSPX9Kv46HmX4Gx8",
        "sha256+b64u:LCa0a2j_xo_5m0U8HTBBNBNCLXBkg7-g-YpeiGJm564",
        "a.b_c-d:=",
    ] {
        let digest: Digest = valid.parse().unwrap();
        assert_eq!(digest.to_string(), valid);
    }
    let unknown: Digest = "sha256+b64u:abc".parse().unwrap();
    assert_eq!(
        (unknown.algorithm(), unknown.encoded()),
        ("sha256+b64u", "abc")
    );
    assert_eq!(unknown.registered(), None);
    for invalid in [
        "",
        "sha256",
        ":abc",
        "sha256:",
        "SHA256:abc",
        "sha256+:abc",
        "+a:abc",
        "a..b:abc",
        "a:ab/c",
        "a:ab:c",
        // Registered algorithms are lowercase hex of their length.
        "sha256:2CF24DBA5FB0A30E26E83B2AC5B9E29E1B161E5C1FA7425E73043362938B9824",
        "sha256:2cf24dba",
        "sha512:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
    ] {
        assert!(
            matches!(invalid.parse::<Digest>(), Err(Error::Digest { .. })),
            "{invalid}"
        );
    }
}

#[test]
fn digests_verify_and_convert() {
    let digest = Digest::sha256(b"hello");
    assert_eq!(digest.as_str(), HELLO_SHA256);
    assert_eq!(digest.registered(), Some(Algorithm::Sha256));
    digest.verify(b"hello").unwrap();
    assert!(matches!(digest.verify(b"hullo"), Err(Error::Mismatch)));
    assert!(Fact::new(digest.clone(), "hello".into()).is_ok());

    let cid = digest.cid().unwrap();
    assert_eq!(cid, Cid64::from(Sha256::of(b"hello")));
    assert_eq!(Digest::from_cid(&cid).unwrap(), digest);
    assert_eq!(Digest::from(Sha256::of(b"hello")), digest);
    assert_eq!(Sha256::try_from(&digest).unwrap(), Sha256::of(b"hello"));

    let sha512 = Digest::of(Algorithm::Sha512, b"hello");
    assert_eq!(sha512.encoded().len(), 128);
    sha512.verify(b"hello").unwrap();
    let cid = sha512.cid().unwrap();
    assert_eq!(cid.format(), Format::SHA2_512);
    assert_eq!(cid.digest().len(), 64);
    assert_eq!(Digest::from_cid(&cid).unwrap(), sha512);
    assert!(matches!(
        Sha256::try_from(&sha512),
        Err(Error::Unsupported { .. })
    ));

    let unknown: Digest = "md5:abc".parse().unwrap();
    for result in [unknown.verify(b""), unknown.cid().map(drop)] {
        assert!(matches!(result, Err(Error::Unsupported { .. })));
    }
    let blake3 = Cid64::from(covalence_lib_cid::Blake3::of(b"hello"));
    assert!(matches!(
        Digest::from_cid(&blake3),
        Err(Error::Unsupported { .. })
    ));
}

#[test]
fn names_and_tags() {
    for valid in [
        "a",
        "library/ubuntu",
        "a.b_c__d---e/f0",
        "conformance/test-1",
    ] {
        assert_eq!(valid.parse::<Name>().unwrap().as_str(), valid);
    }
    let longest = ["a"; 128].join("/");
    assert_eq!(longest.len(), 255);
    assert!(longest.parse::<Name>().is_ok());
    for invalid in [
        "",
        "A",
        "a/",
        "/a",
        "a//b",
        "-a",
        "a-",
        "a..b",
        "a___b",
        "a:b",
        "a@b",
        &format!("{longest}a"),
    ] {
        assert!(
            matches!(invalid.parse::<Name>(), Err(Error::Name { .. })),
            "{invalid}"
        );
    }
    for valid in ["latest", "v1.0", "_x", "A-b.C_d", &"t".repeat(128)] {
        assert_eq!(valid.parse::<Tag>().unwrap().as_str(), valid);
    }
    for invalid in ["", ".x", "-x", "a/b", "a:b", &"t".repeat(129)] {
        assert!(
            matches!(invalid.parse::<Tag>(), Err(Error::Tag { .. })),
            "{invalid}"
        );
    }
}

#[test]
fn references() {
    let tag: Reference = "latest".parse().unwrap();
    assert!(matches!(&tag, Reference::Tag(tag) if tag.as_str() == "latest"));
    let digest: Reference = HELLO_SHA256.parse().unwrap();
    assert_eq!(digest, Reference::Digest(Digest::sha256(b"hello")));
    assert!("sha256:bad".parse::<Reference>().is_err());
    assert!(".bad".parse::<Reference>().is_err());

    for text in [
        "a/b",
        "a/b:v1",
        &format!("a/b@{HELLO_SHA256}"),
        &format!("a/b:v1@{HELLO_SHA256}"),
    ] {
        let image: ImageReference = text.parse().unwrap();
        assert_eq!(image.to_string(), text);
    }
    let image: ImageReference = format!("a/b:v1@{HELLO_SHA256}").parse().unwrap();
    assert_eq!(image.reference(), Some(digest));
    let image: ImageReference = "a/b:latest".parse().unwrap();
    assert_eq!(image.reference(), Some(tag));
    assert_eq!("a".parse::<ImageReference>().unwrap().reference(), None);
    for invalid in ["", "A", "a:", "a:.x", "a@sha256:x", "host:5000/a"] {
        assert!(
            matches!(
                invalid.parse::<ImageReference>(),
                Err(Error::Reference { .. })
            ),
            "{invalid}"
        );
    }
}

#[test]
fn manifests_keep_unknown_fields() {
    let config = Digest::sha256(b"{}");
    let layer = Digest::sha256(b"layer");
    let json = json!({
        "schemaVersion": 2,
        "mediaType": media_type::OCI_MANIFEST,
        "artifactType": "application/example",
        "config": {"mediaType": media_type::OCI_CONFIG, "digest": config, "size": 2},
        "layers": [{
            "mediaType": media_type::OCI_LAYER_GZIP,
            "digest": layer,
            "size": 5,
            "urls": ["https://example.com/layer"],
            "annotations": {"org.opencontainers.image.title": "layer"},
            "data": "bGF5ZXI="
        }],
        "annotations": {"a": "b"}
    });
    let manifest = Manifest::from_json(json.to_string().as_bytes()).unwrap();
    assert_eq!(manifest.config.digest, config);
    assert_eq!(manifest.layers[0].size, 5);
    assert_eq!(manifest.layers[0].extra["data"], "bGF5ZXI=");
    assert_eq!(manifest.extra["artifactType"], "application/example");
    let back: Value = serde_json::from_slice(&manifest.to_json()).unwrap();
    assert_eq!(back, json);

    let docker = json!({
        "schemaVersion": 2,
        "mediaType": media_type::DOCKER_MANIFEST,
        "config": {"mediaType": media_type::DOCKER_CONFIG, "digest": config, "size": 2},
        "layers": []
    });
    let manifest = Manifest::from_json(docker.to_string().as_bytes()).unwrap();
    assert_eq!(
        manifest.media_type.as_deref(),
        Some(media_type::DOCKER_MANIFEST)
    );

    let v1 = json!({"schemaVersion": 1, "config": docker["config"], "layers": []});
    assert!(matches!(
        Manifest::from_json(v1.to_string().as_bytes()),
        Err(Error::SchemaVersion { version: 1 })
    ));
    let bad_digest = json!({
        "schemaVersion": 2,
        "config": {"mediaType": "x", "digest": "sha256:abc", "size": 2},
        "layers": []
    });
    for bad in [&bad_digest.to_string(), "{", "[]"] {
        assert!(matches!(
            Manifest::from_json(bad.as_bytes()),
            Err(Error::Json { .. })
        ));
    }
}

#[test]
fn indexes_carry_platforms() {
    let json = json!({
        "schemaVersion": 2,
        "mediaType": media_type::OCI_INDEX,
        "manifests": [{
            "mediaType": media_type::OCI_MANIFEST,
            "digest": Digest::sha256(b"m"),
            "size": 1,
            "platform": {
                "architecture": "arm64",
                "os": "windows",
                "os.version": "10.0.17763.1040",
                "os.features": ["win32k"],
                "variant": "v8",
                "features": ["sse4"]
            }
        }]
    });
    let index = Index::from_json(json.to_string().as_bytes()).unwrap();
    let platform = index.manifests[0].platform.as_ref().unwrap();
    assert_eq!(platform.os_version.as_deref(), Some("10.0.17763.1040"));
    assert_eq!(platform.os_features, ["win32k"]);
    assert_eq!(platform.extra["features"], json!(["sse4"]));
    let back: Value = serde_json::from_slice(&index.to_json()).unwrap();
    assert_eq!(back, json);
    assert!(media_type::is_index(media_type::DOCKER_MANIFEST_LIST));
    assert!(!media_type::is_index(media_type::OCI_MANIFEST));
}
