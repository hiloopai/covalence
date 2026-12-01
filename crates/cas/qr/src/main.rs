use std::{fs::File, io::BufReader, num::NonZeroU64, path::PathBuf};

use covalence_cas_object_index::{
    DomainId, ObjectId,
    assembly::{
        AssemblyProfile, Cardinality, ChildProfileRule, ChildrenVerified, MembershipMode,
        ObservationLaw, RepeatedMode, RoleSpec,
    },
    citation::PayloadProfile,
};
use covalence_cas_qr::{
    Alias, Assembly, DEFAULT_BODY_LIMIT, Ecc, HttpCas, Object, Observation, Origin, Registry,
    Symbol, Tag, resolve,
};
use covalence_cas_trait::Get;
use covalence_lib_cid::{Bdasl, Cid, Codec, O256};
use covalence_lib_cli::clap::{self, Args, Parser, Subcommand, ValueEnum};
use covalence_lib_dasl::Value;
use covalence_lib_error::miette::{IntoDiagnostic, Result, miette};
use data_encoding::{BASE32_NOPAD_NOCASE, HEXLOWER};
use serde::Deserialize;
use serde_json::json;

type Block = Cid<Bdasl>;

#[derive(Parser)]
#[command(about = "Encode, render and verify content-addressed QR tags")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Construct a canonical tag and report its QR budget on stderr.
    Encode(Box<Encode>),
    /// Print canonical tag metadata as JSON.
    Decode { tag: String },
    /// Render a canonical tag.
    Render {
        tag: String,
        #[arg(long, value_enum, default_value = "svg")]
        format: Format,
        #[command(flatten)]
        qr: Qr,
    },
    /// Check public HTTP bytes and any selected object or assembly.
    Resolve {
        tag: String,
        #[arg(long)]
        json: bool,
        /// Limit each HTTP block body in bytes.
        #[arg(long, default_value_t = DEFAULT_BODY_LIMIT)]
        max_bytes: u64,
        /// Load trusted assembly profiles from a JSON file.
        #[arg(long)]
        profiles: Option<PathBuf>,
    },
}

#[derive(Args)]
struct Encode {
    /// Raw or DRISL BLAKE3 CID. With --object, use the commit or snapshot CID.
    cid: Block,
    #[arg(long)]
    origin: Option<Origin>,
    /// Object identity as 64 lowercase hexadecimal digits.
    #[arg(long, value_parser = identity)]
    object: Option<O256>,
    /// Interpret the object root as a snapshot descriptor.
    #[arg(long, requires = "object")]
    snapshot: bool,
    /// Arena identity as 64 lowercase hexadecimal digits.
    #[arg(long, alias = "arena", requires = "object", value_parser = identity)]
    domain: Option<O256>,
    #[arg(long, requires = "domain")]
    slot: Option<NonZeroU64>,
    /// Profile version and optional selector path (e.g. example.v1/items:i0).
    #[arg(long)]
    profile: Option<Assembly>,
    /// Name of a trusted observation law.
    #[arg(long)]
    law: Option<String>,
    /// Optional peer DRISL BLAKE3 CID.
    #[arg(long, requires = "law")]
    peer: Option<Block>,
    #[command(flatten)]
    qr: Qr,
}

#[derive(Args)]
struct Qr {
    #[arg(long, value_enum, default_value = "m", ignore_case = true)]
    ecc: Level,
    #[arg(long, default_value_t = 12, value_parser = clap::value_parser!(u8).range(1..=40))]
    max_version: u8,
}

#[derive(Clone, ValueEnum)]
enum Level {
    L,
    M,
    Q,
    H,
}

#[derive(Clone, ValueEnum)]
enum Format {
    Svg,
    Unicode,
    Ascii,
}

impl Qr {
    fn symbol(&self, tag: &Tag) -> Result<Symbol> {
        let ecc = match self.ecc {
            Level::L => Ecc::L,
            Level::M => Ecc::M,
            Level::Q => Ecc::Q,
            Level::H => Ecc::H,
        };
        Symbol::new(tag, ecc, self.max_version).into_diagnostic()
    }
}

fn identity(text: &str) -> std::result::Result<O256, &'static str> {
    HEXLOWER
        .decode(text.as_bytes())
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .map(O256::from_array)
        .ok_or("expected 64 lowercase hexadecimal digits")
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Encode(args) => {
            let mut tag = Tag::block(args.cid);
            tag.origin = args.origin.unwrap_or_default();
            tag.object = args.object.map(|id| Object {
                id: ObjectId(id),
                alias: args.domain.map(|domain| Alias {
                    domain: DomainId(domain),
                    slot: args.slot,
                }),
            });
            tag.snapshot = args.snapshot;
            tag.assembly = args.profile;
            tag.observation = args.law.map(|law| Observation {
                law,
                peer: args.peer,
            });
            let budget = args.qr.symbol(&tag)?.budget();
            eprintln!("{}", serde_json::to_string(&budget).into_diagnostic()?);
            println!("{}", tag.encode().into_diagnostic()?);
        }
        Command::Decode { tag } => print_decode(&Tag::decode(&tag).into_diagnostic()?)?,
        Command::Render { tag, format, qr } => {
            let symbol = qr.symbol(&Tag::decode(&tag).into_diagnostic()?)?;
            print!(
                "{}",
                match format {
                    Format::Svg => symbol.svg(),
                    Format::Unicode => symbol.terminal(false),
                    Format::Ascii => symbol.terminal(true),
                }
            );
        }
        Command::Resolve {
            tag,
            json,
            max_bytes,
            profiles,
        } => {
            let tag = Tag::decode(&tag).into_diagnostic()?;
            let specs: Vec<ProfileSpec> = match profiles {
                Some(path) => {
                    serde_json::from_reader(BufReader::new(File::open(path).into_diagnostic()?))
                        .into_diagnostic()?
                }
                None => Vec::new(),
            };
            with_profiles(&specs, Vec::new(), |profiles| {
                inspect(&tag, max_bytes, json, profiles)
            })?;
        }
    }
    Ok(())
}

fn print_decode(tag: &Tag) -> Result<()> {
    let object = tag.object.as_ref().map(|object| {
        json!({
            "id": object.id.0.to_string(),
            "root_kind": if tag.snapshot { "snapshot" } else { "commit" },
            "domain": object.alias.as_ref().map(|alias| alias.domain.0.to_string()),
            "slot": object.alias.as_ref().and_then(|alias| alias.slot.map(NonZeroU64::get)),
        })
    });
    let text = tag.encode().into_diagnostic()?;
    let assembly = tag.assembly.as_ref().map(|assembly| {
        json!({
            "profile": assembly.profile,
            "selector_path": assembly.path.iter().map(|step| {
                use covalence_cas_qr::Selector;
                let selector = match &step.selector {
                    Selector::Position(pos) => json!({"position": pos}),
                    Selector::Key(key) => json!({"key": HEXLOWER.encode(key)}),
                    Selector::Member(cid) => json!({"member": cid.to_string()}),
                };
                json!({"role": step.role, "selector": selector})
            }).collect::<Vec<_>>(),
        })
    });
    let observation = tag.observation.as_ref().map(|observation| {
        json!({
            "law": observation.law,
            "peer": observation.peer.map(|peer| peer.to_string()),
        })
    });
    let metadata = json!({
        "tag": text,
        "root": tag.root.to_string(),
        "root_codec": if tag.root.codec() == Codec::Raw.code() { "raw" } else { "drisl" },
        "blake3": BASE32_NOPAD_NOCASE.encode(tag.root.digest()).to_ascii_lowercase(),
        "origin": tag.origin.to_string(),
        "root_url": tag.root_url().into_diagnostic()?,
        "object": object,
        "assembly": assembly,
        "observation": observation,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&metadata).into_diagnostic()?
    );
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileSpec {
    id: String,
    #[serde(default)]
    identity_fields: Vec<String>,
    roles: Vec<Role>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Role {
    name: String,
    membership: Membership,
    min: u64,
    max: u64,
    children: Vec<Child>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Membership {
    Ordered,
    Keyed,
    Set,
    Sequence,
    Multiset,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Child {
    Raw,
    Record(String),
    Assembly(String),
}

fn with_profiles<'a>(
    specs: &'a [ProfileSpec],
    profiles: Vec<&'a AssemblyProfile<'a>>,
    inspect: impl FnOnce(&[&AssemblyProfile<'_>]) -> Result<()>,
) -> Result<()> {
    let Some((spec, rest)) = specs.split_first() else {
        return inspect(&profiles);
    };
    if profiles.iter().any(|profile| profile.profile_id == spec.id) {
        return Err(miette!("duplicate assembly profile {}", spec.id));
    }
    let child_rules: Vec<Vec<_>> = spec
        .roles
        .iter()
        .map(|role| {
            role.children
                .iter()
                .map(|child| match child {
                    Child::Raw => Ok(ChildProfileRule::Raw),
                    Child::Record(tag) => Ok(ChildProfileRule::Record(PayloadProfile {
                        tag,
                        validate: |_| true,
                    })),
                    Child::Assembly(id) => profiles
                        .iter()
                        .copied()
                        .find(|p| p.profile_id == id)
                        .map(ChildProfileRule::Assembly)
                        .ok_or_else(|| {
                            miette!("child profile {id} must be declared before {}", spec.id)
                        }),
                })
                .collect::<Result<_>>()
        })
        .collect::<Result<_>>()?;
    let roles: Vec<_> = spec
        .roles
        .iter()
        .zip(&child_rules)
        .map(|(role, allowed_child_profiles)| RoleSpec {
            name: &role.name,
            allowed_child_profiles,
            cardinality: Cardinality {
                min: role.min,
                max: role.max,
            },
            membership: match role.membership {
                Membership::Ordered => MembershipMode::Ordered,
                Membership::Keyed => MembershipMode::Keyed,
                Membership::Set => MembershipMode::Set,
                Membership::Sequence => MembershipMode::Repeated(RepeatedMode::Sequence),
                Membership::Multiset => MembershipMode::Repeated(RepeatedMode::Multiset),
            },
        })
        .collect();
    let metadata: Vec<_> = spec.identity_fields.iter().map(String::as_str).collect();
    let profile = AssemblyProfile {
        profile_id: &spec.id,
        identity_metadata_keys: &metadata,
        roles: &roles,
    };
    let mut next = vec![&profile];
    next.extend(profiles);
    with_profiles(rest, next, inspect)
}

fn inspect(tag: &Tag, max_bytes: u64, json: bool, profiles: &[&AssemblyProfile<'_>]) -> Result<()> {
    let registry = Registry {
        profiles,
        laws: &[&ObservationLaw {
            observation: "vc.cov.observe.same-fields.v1",
            evaluate: same_fields,
        }],
    };

    let cas = HttpCas::new(tag.origin.clone(), max_bytes);
    let root_size = cas
        .size(&tag.root.into())
        .into_diagnostic()?
        .ok_or_else(|| miette!("missing block {}", tag.root))?;
    let report = resolve(tag, &cas, &registry, None).into_diagnostic()?;
    let size = if tag.object.is_some() {
        let cid: Cid = report.cid.parse().into_diagnostic()?;
        cas.size(&cid)
            .into_diagnostic()?
            .ok_or_else(|| miette!("missing block {cid}"))?
    } else {
        root_size
    };
    if size != report.bytes as u64 {
        return Err(miette!(
            "HTTP HEAD length {size} disagrees with verified GET length {}",
            report.bytes
        ));
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).into_diagnostic()?
        );
    } else {
        print!("{report}");
    }
    Ok(())
}

fn same_fields(left: &ChildrenVerified<'_>, right: &ChildrenVerified<'_>) -> bool {
    match (left.assembly().value(), right.assembly().value()) {
        (Value::Map(left), Value::Map(right)) => left
            .iter()
            .filter(|(key, _)| *key != "$type")
            .eq(right.iter().filter(|(key, _)| *key != "$type")),
        _ => false,
    }
}
