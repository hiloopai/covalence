use super::{Access, CachedToken, OutboundResolver, RegistryConfig, Transport, token_key};
use crate::{Anonymous, RegistryReference};
use covalence_lib_error::BoxError;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use url::{Position, Url};

fn input<'a>(vector: &'a Value, key: &str) -> &'a str {
    vector[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}: {vector}"))
}

fn reference(origin: &Url, repo: &str) -> RegistryReference {
    format!(
        "{}/{repo}",
        &origin[Position::BeforeHost..Position::AfterPort]
    )
    .parse()
    .unwrap()
}

#[test]
fn lean_origin_vectors_replay_in_the_transport() -> Result<(), BoxError> {
    let vectors: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../formal/models/RegistryOrigin/vectors/registry-origin.json"
    ))?;
    let root = Url::parse("https://registry.example:443/")?;
    let repo = "team/demo";
    let default = reference(&root, repo);
    for vector in vectors {
        let name = input(&vector, "name");
        match input(&vector, "kind") {
            path @ ("redirect" | "descriptor") => {
                let origin = Url::parse(input(&vector, "registry"))?;
                let destination = Url::parse(input(&vector, "destination"))?;
                let reference = reference(&origin, repo);
                let insecure = vector["insecure"].as_bool().unwrap();
                let mut policy = RegistryConfig::default().insecure_http(insecure);
                for approved in vector["redirects"].as_array().unwrap() {
                    policy = policy
                        .trust_blob_redirect(reference.registry(), approved.as_str().unwrap())?;
                }
                for approved in vector["descriptors"].as_array().unwrap() {
                    policy = policy
                        .trust_descriptor_url(reference.registry(), approved.as_str().unwrap())?;
                }
                let destination_allowed = policy.descriptor(&reference, &destination);
                let transport = Transport::new(policy, Arc::new(Anonymous));
                let resolver = OutboundResolver {
                    allow_http_loopback: insecure,
                };
                let address_allowed = resolver.allows(
                    &destination.as_str().parse()?,
                    input(&vector, "ip").parse()?,
                );
                let outbound = if path == "redirect" {
                    transport
                        .redirect_outbound(
                            &reference,
                            &origin,
                            &destination,
                            vector["alreadyOutbound"].as_bool().unwrap(),
                        )
                        .ok()
                } else {
                    destination_allowed.then_some(true)
                }
                .filter(|outbound| !*outbound || address_allowed);
                let actual = outbound
                    .map(|outbound| json!(outbound))
                    .unwrap_or(Value::Null);
                assert_eq!(actual, vector["result"]["outbound"], "{name}");
            }
            "realm" => {
                let policy = RegistryConfig::default().trust_realm(
                    default.registry(),
                    input(&vector, "pinned"),
                    input(&vector, "service"),
                )?;
                let accepted = policy
                    .realm(
                        &default,
                        &root,
                        input(&vector, "challenge"),
                        Some(input(&vector, "challengedService")),
                    )
                    .is_ok();
                assert_eq!(json!(accepted), vector["allowed"], "{name}");
            }
            "cache" => {
                let config = RegistryConfig::default().trust_realm(
                    default.registry(),
                    "https://auth.example/token",
                    "registry-service",
                )?;
                let client = Transport::new(config, Arc::new(Anonymous));
                let start = Instant::now();
                client.tokens.lock().unwrap().insert(
                    token_key(&default, &root, Access::Pull),
                    CachedToken {
                        realm: super::Realm {
                            url: Url::parse(input(&vector, "realm"))?,
                            service: Some(input(&vector, "service").into()),
                        },
                        token: "fixture".into(),
                        expiry: start + Duration::from_secs(10),
                    },
                );
                let destination = Url::parse(input(&vector, "registry"))?;
                let request = reference(&destination, input(&vector, "repository"));
                let access = if input(&vector, "action") == "pull" {
                    Access::Pull
                } else {
                    Access::Push
                };
                let key = token_key(&request, &destination, access);
                let accepted = client
                    .cached_token(
                        &request,
                        &destination,
                        &key,
                        start + Duration::from_secs(vector["now"].as_u64().unwrap()),
                    )?
                    .is_some();
                assert_eq!(json!(accepted), vector["allowed"], "{name}");
            }
            "upload" => {
                let client = Transport::new(RegistryConfig::default(), Arc::new(Anonymous));
                let mut destination = Url::parse(input(&vector, "destination"))?;
                let prefix = "/v2/team/demo/blobs/uploads/";
                let path = if vector["repositoryPath"] == true {
                    "/v2/team/demo/blobs/uploads/id"
                } else {
                    "/v2/team/other/blobs/uploads/id"
                };
                destination.set_path(path);
                let accepted = client
                    .upload_location(&default, &root, destination.as_str(), prefix)
                    .is_ok();
                assert_eq!(json!(accepted), vector["allowed"], "{name}");
            }
            _ => panic!("unknown vector: {name}"),
        }
    }
    Ok(())
}
