use covalence_app_sandbox::{
    Record,
    capabilities::{Continuity, Gpu, Mount, Requirements},
    sandbox::Policy,
};

#[test]
fn resource_grants_are_addressed_and_mounts_cannot_shadow_one_another() {
    let n = 2.try_into().unwrap();
    let mount = |path: &str| Mount {
        volume: "artifact".into(),
        target: path.parse().unwrap(),
        read_only: true,
    };
    let mut policy = Policy {
        cpu_millis: n,
        memory_mib: n,
        https_hosts: Default::default(),
        requirements: Requirements {
            gpu: Some(Gpu {
                model: "H100".into(),
                count: n,
            }),
            disk_gib: Some(n),
            idle_seconds: Some(n),
            suspend_on_idle: Some(Continuity::Memory),
            nested_docker: true,
            reuse_setup: true,
            internet: true,
            mounts: vec![mount("/data")],
            extensions: [("example.com/region".into(), "eu".into())].into(),
        },
    };
    let id = policy.link().unwrap();
    assert_eq!(
        Policy::decode(id, policy.encode().unwrap().into()).unwrap(),
        policy
    );
    policy.requirements.mounts[0].read_only = false;
    assert_ne!(id, policy.link().unwrap());
    policy.requirements.mounts.push(mount("/data/child"));
    assert!(policy.link().is_err());
    policy.requirements.mounts.clear();
    policy.https_hosts.insert("example.org".parse().unwrap());
    assert!(policy.link().is_err());
    policy.https_hosts.clear();
    assert!(policy.link().is_ok());
    policy.requirements.idle_seconds = None;
    assert!(policy.link().is_err());
    policy.requirements.suspend_on_idle = None;
    let extensions = &mut policy.requirements.extensions;
    extensions.insert("region".into(), "eu".into());
    assert!(policy.link().is_err());
}
