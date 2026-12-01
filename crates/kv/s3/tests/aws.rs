//! [`S3Kv::from_aws`] and [`VersionedS3`] under controlled AWS and proxy
//! settings. The SDK reads the process environment and the home directory,
//! so each test runs again in a child process with only synthetic settings.

use std::{env, fs, process::Command};

use covalence_kv_s3::{AwsOptions, Credentials, Error, S3Kv, VersionedS3, versioned::Identity};

/// Set in the child process.
const CHILD: &str = "COVALENCE_KV_S3_TEST_CHILD";

/// Run the test `name` in a child process with an empty home directory, no
/// instance metadata, and require it to pass.
fn in_child(name: &str) {
    in_child_with(name, &[]);
}

/// [`in_child`], with `vars` also set.
fn in_child_with(name: &str, vars: &[(&str, &str)]) {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env::current_exe().unwrap())
        .args([name, "--exact", "--test-threads=1"])
        .env_clear()
        .env(CHILD, "1")
        .env("HOME", home.path())
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{report}");
    assert!(report.contains("1 passed"), "{report}");
}

#[test]
fn missing_region_fails_inside_an_async_task() {
    if env::var_os(CHILD).is_none() {
        return in_child("missing_region_fails_inside_an_async_task");
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let result =
        runtime.block_on(async { S3Kv::from_aws("s3://bucket/".parse()?, &AwsOptions::default()) });
    assert!(matches!(result, Err(Error::Region)), "{result:?}");
}

#[test]
fn default_endpoints_follow_the_partition() {
    if env::var_os(CHILD).is_none() {
        return in_child("default_endpoints_follow_the_partition");
    }
    for (region, host) in [
        ("us-east-1", "s3.us-east-1.amazonaws.com"),
        ("cn-north-1", "s3.cn-north-1.amazonaws.com.cn"),
        ("cn-northwest-1", "s3.cn-northwest-1.amazonaws.com.cn"),
    ] {
        let options = AwsOptions {
            region: Some(region.into()),
            ..AwsOptions::default()
        };
        let kv = S3Kv::from_aws("s3://bucket/".parse().unwrap(), &options).unwrap();
        let debug = format!("{kv:?}");
        assert!(debug.contains(&format!("Domain({host:?})")), "{debug}");
    }
}

#[test]
fn acceleration_names_the_bucket_host() {
    if env::var_os(CHILD).is_none() {
        return in_child("acceleration_names_the_bucket_host");
    }
    let options = AwsOptions {
        region: Some("us-east-1".into()),
        accelerate: true,
        ..AwsOptions::default()
    };
    let kv = S3Kv::from_aws("s3://bucket/".parse().unwrap(), &options).unwrap();
    let debug = format!("{kv:?}");
    assert!(
        debug.contains("Domain(\"bucket.s3-accelerate.amazonaws.com\")"),
        "{debug}"
    );
}

#[test]
fn a_configured_endpoint_overrides_acceleration() {
    if env::var_os(CHILD).is_none() {
        return in_child_with(
            "a_configured_endpoint_overrides_acceleration",
            &[("AWS_ENDPOINT_URL", "http://127.0.0.1:9000")],
        );
    }
    let options = AwsOptions {
        region: Some("us-east-1".into()),
        accelerate: true,
        ..AwsOptions::default()
    };
    let kv = S3Kv::from_aws("s3://bucket/".parse().unwrap(), &options).unwrap();
    let debug = format!("{kv:?}");
    assert!(debug.contains("127.0.0.1"), "{debug}");
    assert!(!debug.contains("s3-accelerate"), "{debug}");
}

mod support;

/// Synthetic credentials and region for the child process.
const SYNTHETIC: [(&str, &str); 3] = [
    ("AWS_ACCESS_KEY_ID", "AKIDSYNTHETIC"),
    ("AWS_SECRET_ACCESS_KEY", "synthetic-secret"),
    ("AWS_REGION", "us-east-1"),
];

/// In the child: send one HEAD with [`VersionedS3::from_aws`] and expect a
/// 404 miss.
fn head_from_child() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let s3 = VersionedS3::from_aws("bucket", &AwsOptions::default()).unwrap();
    assert_eq!(runtime.block_on(s3.head("key")).unwrap(), None);
}

/// A port with no server: a request sent there would be refused.
fn unused_endpoint() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// Run the child with `vars` and the synthetic identity, and return the
/// request the endpoint answering 404 received.
fn served_head(name: &str, vars: impl Fn(&str) -> Vec<(&'static str, String)>) -> String {
    let (endpoint, server) = support::fake(vec![support::response("404 Not Found", &[], "")]);
    let vars = vars(&endpoint);
    let vars: Vec<_> = SYNTHETIC
        .iter()
        .copied()
        .chain(vars.iter().map(|(name, value)| (*name, value.as_str())))
        .collect();
    in_child_with(name, &vars);
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 1);
    let request = requests.into_iter().next().unwrap();
    // The messages leave out the request, which holds a signature.
    assert!(
        request.starts_with("HEAD /bucket/key HTTP/1.1\r\n"),
        "unexpected request line"
    );
    assert!(
        request.contains("Credential=AKIDSYNTHETIC/"),
        "the child does not sign with the synthetic identity"
    );
    request
}

#[test]
fn versioned_ignores_proxy_variables() {
    if env::var_os(CHILD).is_some() {
        let endpoint = env::var("COVALENCE_TEST_ENDPOINT").unwrap();
        let identity = Identity::Static(Credentials::new("AKIDSYNTHETIC", "synthetic-secret"));
        let s3 =
            VersionedS3::at("bucket", "us-east-1", &endpoint.parse().unwrap(), identity).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert_eq!(runtime.block_on(s3.head("key")).unwrap(), None);
        return;
    }
    // A local stand-in for a proxy: it would answer, but must not be asked.
    let (proxy, proxied) = support::fake(vec![support::response("404 Not Found", &[], "")]);
    let (endpoint, server) = support::fake(vec![support::response("404 Not Found", &[], "")]);
    let mut vars = vec![("COVALENCE_TEST_ENDPOINT", endpoint.as_str())];
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        vars.push((name, proxy.as_str()));
    }
    in_child_with("versioned_ignores_proxy_variables", &vars);
    assert_eq!(server.join().unwrap().len(), 1);
    assert!(proxied.join().unwrap().is_empty(), "the proxy was used");
}

#[test]
fn versioned_prefers_the_s3_endpoint_variable() {
    if env::var_os(CHILD).is_some() {
        return head_from_child();
    }
    served_head("versioned_prefers_the_s3_endpoint_variable", |endpoint| {
        vec![
            ("AWS_ENDPOINT_URL", unused_endpoint()),
            ("AWS_ENDPOINT_URL_S3", endpoint.to_owned()),
        ]
    });
}

#[test]
fn versioned_falls_back_to_the_global_endpoint_variable() {
    if env::var_os(CHILD).is_some() {
        return head_from_child();
    }
    served_head(
        "versioned_falls_back_to_the_global_endpoint_variable",
        |endpoint| vec![("AWS_ENDPOINT_URL", endpoint.to_owned())],
    );
}

#[test]
fn versioned_uses_the_profile_s3_service_endpoint() {
    if env::var_os(CHILD).is_some() {
        return head_from_child();
    }
    let config = tempfile::NamedTempFile::new().unwrap();
    served_head(
        "versioned_uses_the_profile_s3_service_endpoint",
        |endpoint| {
            let profile = format!(
                "[default]\nendpoint_url = {}\nservices = local\n\n\
                 [services local]\ns3 =\n  endpoint_url = {endpoint}\n",
                unused_endpoint()
            );
            fs::write(config.path(), profile).unwrap();
            vec![(
                "AWS_CONFIG_FILE",
                config.path().to_str().unwrap().to_owned(),
            )]
        },
    );
}

#[test]
fn versioned_refuses_unsafe_configured_endpoints() {
    if env::var_os(CHILD).is_none() {
        for endpoint in ["http://s3.example.com", "http://169.254.169.254"] {
            let vars: Vec<_> = SYNTHETIC
                .iter()
                .copied()
                .chain([("AWS_ENDPOINT_URL_S3", endpoint)])
                .collect();
            in_child_with("versioned_refuses_unsafe_configured_endpoints", &vars);
        }
        return;
    }
    let result = VersionedS3::from_aws("bucket", &AwsOptions::default());
    assert!(matches!(result, Err(Error::Origin)), "{result:?}");
}

#[test]
fn ignored_endpoints_fall_back_to_aws() {
    if env::var_os(CHILD).is_none() {
        let vars: Vec<_> = SYNTHETIC
            .iter()
            .copied()
            .chain([
                ("AWS_ENDPOINT_URL_S3", "http://127.0.0.1:1"),
                ("AWS_IGNORE_CONFIGURED_ENDPOINT_URLS", "true"),
            ])
            .collect();
        return in_child_with("ignored_endpoints_fall_back_to_aws", &vars);
    }
    // No request is sent: only the configuration is checked.
    let s3 = VersionedS3::from_aws("bucket", &AwsOptions::default()).unwrap();
    let debug = format!("{s3:?}");
    assert!(
        debug.contains("https://s3.us-east-1.amazonaws.com/"),
        "{debug}"
    );
    let kv = S3Kv::from_aws("s3://bucket/".parse().unwrap(), &AwsOptions::default()).unwrap();
    let debug = format!("{kv:?}");
    assert!(debug.contains("s3.us-east-1.amazonaws.com"), "{debug}");
}

#[test]
fn kv_prefers_the_s3_endpoint_variable() {
    if env::var_os(CHILD).is_none() {
        return in_child_with(
            "kv_prefers_the_s3_endpoint_variable",
            &[
                ("AWS_REGION", "us-east-1"),
                ("AWS_ENDPOINT_URL", "http://127.0.0.1:9001"),
                ("AWS_ENDPOINT_URL_S3", "http://127.0.0.1:9002"),
            ],
        );
    }
    let kv = S3Kv::from_aws("s3://bucket/".parse().unwrap(), &AwsOptions::default()).unwrap();
    let debug = format!("{kv:?}");
    assert!(debug.contains("9002"), "{debug}");
    assert!(!debug.contains("9001"), "{debug}");
}

#[test]
fn versioned_acceleration_puts_the_bucket_in_the_host() {
    if env::var_os(CHILD).is_none() {
        return in_child_with(
            "versioned_acceleration_puts_the_bucket_in_the_host",
            &SYNTHETIC,
        );
    }
    let options = AwsOptions {
        accelerate: true,
        ..AwsOptions::default()
    };
    let s3 = VersionedS3::from_aws("bucket", &options).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // Presigning sends nothing.
    let lease = runtime.block_on(s3.lease()).unwrap();
    let presign = |key| {
        let request = covalence_kv_s3::versioned::Presign {
            method: "GET",
            key,
            query: &[],
            signed_headers: &[],
        };
        let at = std::time::SystemTime::now();
        s3.presign(&lease, &request, at, std::time::Duration::from_secs(60))
            .unwrap()
    };
    let object = presign("a b");
    assert_eq!(
        object.host_str(),
        Some("bucket.s3-accelerate.amazonaws.com")
    );
    assert_eq!(object.path(), "/a%20b");
    assert_eq!(presign("").path(), "/");
}
