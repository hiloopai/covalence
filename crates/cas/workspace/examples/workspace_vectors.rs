//! Worker for replaying dual-cursor vectors against the SQLite workspace API.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_cas_vfs::{Delta, Path, Profile, Tree, closure};
use covalence_cas_workspace::{
    Basis, Commit, Cut, CutState, Durability, DurabilityClass, Error, Outcome, Overlay, ROOT,
    Receipt, RequestId, SnapshotRequest, Store, Workspace, WorkspaceId, receipt,
};
use covalence_lib_cid::{Bdasl, Cid};
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const FILE: &[u8] = b"value";
const ID: WorkspaceId = WorkspaceId([1; 16]);
const PROFILE: Profile = Profile::CANDIDATE;

fn require(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn number(command: &Value, field: &str) -> Result<u64> {
    command[field]
        .as_u64()
        .ok_or_else(|| format!("expected u64 {field}").into())
}

fn text<'value>(command: &'value Value, field: &str) -> Result<&'value str> {
    command[field]
        .as_str()
        .ok_or_else(|| format!("expected string {field}").into())
}

fn request(number: u64) -> RequestId {
    (u128::from(number) | (1 << 127)).to_be_bytes()
}

fn request_number(id: RequestId) -> Result<u64> {
    let number = u64::from_be_bytes(id[8..].try_into()?);
    require(request(number) == id, "unexpected product request ID")?;
    Ok(number)
}

fn project_tree(store: &Store, cid: Cid<Bdasl>) -> Result<u64> {
    let path = Path::parse(FILE)?;
    let tree = Tree::open(store.cas().clone(), PROFILE, cid);
    let bytes = tree.read(&path)?;
    let value = u64::from_be_bytes(bytes.as_ref().try_into()?);
    let canonical = Tree::empty(Arc::new(MemoryCas::default()), PROFILE)?.write(
        &path,
        &value.to_be_bytes(),
        false,
    )?;
    require(
        canonical.root() == cid,
        "tree is not the canonical one-file projection",
    )?;
    Ok(value)
}

fn overlay(
    store: &Store,
    overlay: Option<Overlay>,
    basis: Cid<Bdasl>,
    result: Cid<Bdasl>,
) -> Result<Value> {
    let overlay = overlay.ok_or("BOTH result lacks a labelled overlay")?;
    require(overlay.basis == basis, "overlay names the wrong basis CID")?;
    let replica = Arc::new(MemoryCas::default());
    closure::copy(&**store.cas(), &*replica, [basis])?;
    closure::delta_transfer(&**store.cas(), &*replica, overlay.delta)?;
    let delta = Delta::load(&*replica, overlay.delta)?;
    require(
        delta.is_empty() == (basis == result),
        "wrong empty-overlay status",
    )?;
    let tree = Tree::open(replica, PROFILE, basis);
    require(
        tree.apply(&delta)?.root() == result,
        "overlay did not restore the tree CID",
    )?;
    Ok(json!(overlay.delta.to_string()))
}

fn receipt_view(store: &Store, cut: &Cut, saved: &Receipt, origin: Cid<Bdasl>) -> Result<Value> {
    let previous = saved.previous.ok_or("receipt lacks PREVIOUS overlay")?;
    let durability = match cut.request.durability {
        Durability::Local => DurabilityClass::LocalJournal,
        Durability::LocalDeltaOnRetainedBasis => DurabilityClass::LocalDeltaOnRetainedBasis,
        Durability::Hosted => DurabilityClass::Hosted,
    };
    require(
        saved.workspace == ID
            && saved.profile == PROFILE
            && saved.durability == durability
            && saved.request_id == cut.request.request_id
            && saved.cut == cut.revision
            && saved.previous_version == cut.previous_version
            && previous.basis == cut.previous
            && Some(saved.tree) == cut.tree
            && saved.origin == cut.origin_overlay
            && saved.previous == cut.previous_overlay,
        "receipt disagrees with the persisted cut",
    )?;
    let wire = receipt::encode(saved)?;
    require(
        receipt::decode(&wire)? == *saved,
        "receipt wire roundtrip differs",
    )?;
    require(
        saved.origin.is_some_and(|label| label.basis == origin),
        "receipt origin basis differs",
    )?;
    Ok(json!({
        "request": request_number(saved.request_id)?, "revision": saved.cut,
        "previous": { "generation": saved.previous_version, "tree": project_tree(store, previous.basis)? },
        "tree": project_tree(store, saved.tree)?, "generation": saved.version,
        "wire": wire, "tree_cid": saved.tree.to_string(), "previous_cid": previous.basis.to_string(),
        "pin": saved.pin,
    }))
}

fn cut_view(store: &Store, cut: &Cut, origin: Cid<Bdasl>) -> Result<Value> {
    require(
        cut.origin == origin && cut.request.basis == Basis::Both,
        "wrong cut origin or basis",
    )?;
    require(
        cut.state != CutState::Captured,
        "expected a fully built cut",
    )?;
    require(
        (cut.state == CutState::Committed) == cut.receipt.is_some(),
        "inconsistent receipt presence",
    )?;
    let tree = cut.tree.ok_or("built cut has no tree")?;
    let value = project_tree(store, tree)?;
    let origin_delta = overlay(store, cut.origin_overlay, origin, tree)?;
    let previous_delta = overlay(store, cut.previous_overlay, cut.previous, tree)?;
    let receipt = cut
        .receipt
        .as_ref()
        .map(|saved| receipt_view(store, cut, saved, origin))
        .transpose()?;
    Ok(json!({
        "request": request_number(cut.request.request_id)?, "revision": cut.revision,
        "previous": { "generation": cut.previous_version, "tree": project_tree(store, cut.previous)? },
        "tree": value, "tree_cid": tree.to_string(), "previous_cid": cut.previous.to_string(),
        "origin_delta": origin_delta, "previous_delta": previous_delta,
        "frozen_layer": cut.frozen_layer, "next_layer": cut.next_layer,
        "durability": match cut.request.durability { Durability::Local => "local", Durability::LocalDeltaOnRetainedBasis => "local-delta-on-retained-basis", Durability::Hosted => "hosted" },
        "receipt": receipt,
    }))
}

fn persisted(
    store: &Store,
    ws: &Workspace,
    id: &RequestId,
    receipt: Option<&Receipt>,
) -> Result<Value> {
    let cut = ws.cut(id)?.ok_or("operation did not persist the cut")?;
    require(
        cut.receipt.as_ref() == receipt,
        "returned receipt differs from the stored cut",
    )?;
    cut_view(store, &cut, ws.info()?.origin)
}

fn inspect(store: &Store, ws: &Workspace) -> Result<Value> {
    let info = ws.info()?;
    let ino = ws.lookup(ROOT, FILE)?.ino;
    let bytes = ws.read(ino, 0, 9)?;
    ws.forget(ino, 1);
    let live = u64::from_be_bytes(bytes.as_ref().try_into()?);
    let pending = ws
        .pending()?
        .map(|cut| cut_view(store, &cut, info.origin))
        .transpose()?;
    Ok(json!({
        "local": {"generation": info.version, "tree": project_tree(store, info.previous)?},
        "local_cid": info.previous.to_string(), "fence": info.fence,
        "revision": info.revision, "live": live, "pending": pending,
    }))
}

fn operation(store: &Store, ws: &Workspace, command: &Value) -> Result<Value> {
    match text(command, "op")? {
        "inspect" => inspect(store, ws),
        "write" => {
            let ino = ws.lookup(ROOT, FILE)?.ino;
            let revision = ws.info()?.revision;
            let bytes = number(command, "value")?.to_be_bytes();
            require(ws.write(ino, 0, &bytes)? == 8, "short workspace write")?;
            require(
                ws.info()?.revision == revision + 1,
                "write did not take exactly one revision",
            )?;
            ws.forget(ino, 1);
            Ok(json!({"outcome": "written"}))
        }
        "sync" => {
            let ino = ws.lookup(ROOT, FILE)?.ino;
            ws.fsync(ino)?;
            ws.forget(ino, 1);
            Ok(Value::Null)
        }
        "freeze" => {
            let id = request(number(command, "request")?);
            let durability = match text(command, "durability")? {
                "local" => Durability::Local,
                "hosted" => Durability::Hosted,
                _ => return Err("invalid durability".into()),
            };
            let prior = ws.cut(&id)?;
            match ws.snapshot(SnapshotRequest {
                request_id: id,
                basis: Basis::Both,
                durability,
            }) {
                Ok(Outcome::Committed(saved)) => {
                    let outcome = if prior.is_some_and(|cut| cut.receipt.is_some()) {
                        "replayed"
                    } else {
                        "local_committed"
                    };
                    Ok(json!({"outcome": outcome, "cut": persisted(store, ws, &id, Some(&saved))?}))
                }
                Ok(Outcome::Pending(cut)) => {
                    require(
                        ws.cut(&id)?.as_ref() == Some(&cut),
                        "returned ticket differs from the persisted cut",
                    )?;
                    Ok(
                        json!({"outcome": "frozen", "cut": cut_view(store, &cut, ws.info()?.origin)?}),
                    )
                }
                Err(Error::Busy { .. }) => Ok(json!({"outcome": "busy"})),
                Err(Error::RequestMismatch { .. }) => Ok(json!({"outcome": "request_mismatch"})),
                Err(err) => Err(err.into()),
            }
        }
        "cut" => {
            let id = request(number(command, "request")?);
            let origin = ws.info()?.origin;
            Ok(ws
                .cut(&id)?
                .map(|cut| cut_view(store, &cut, origin))
                .transpose()?
                .unwrap_or(Value::Null))
        }
        "ack" => {
            let id = request(number(command, "request")?);
            let pin = text(command, "pin")?.to_owned();
            let version = number(command, "generation")?;
            match ws.commit(
                &id,
                Commit::Hosted {
                    pin: pin.clone(),
                    version,
                },
            ) {
                Ok(saved) => {
                    require(
                        saved.pin == pin && saved.version == version,
                        "ACK's pin or version differs",
                    )?;
                    Ok(
                        json!({"outcome": "acknowledged", "cut": persisted(store, ws, &id, Some(&saved))?}),
                    )
                }
                Err(Error::UnknownRequest { .. }) => Ok(json!({"outcome": "missing"})),
                Err(Error::Conflict { .. }) => Ok(json!({"outcome": "cursor_conflict"})),
                Err(err) => Err(err.into()),
            }
        }
        _ => Err("unknown worker operation".into()),
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let dir = PathBuf::from(args.next().ok_or("expected state directory")?);
    let mode = args.next().ok_or("expected fresh or reopen")?;
    require(args.next().is_none(), "unexpected trailing arguments")?;
    let store = Store::open(dir, None)?;
    let ws = if mode == "fresh" {
        let origin = Tree::empty(store.cas().clone(), PROFILE)?.write(
            &Path::parse(FILE)?,
            &0_u64.to_be_bytes(),
            false,
        )?;
        store.create(ID, PROFILE, origin.root(), true)?
    } else if mode == "reopen" {
        store.open_workspace(ID)?
    } else {
        return Err("expected fresh or reopen".into());
    };
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let command = serde_json::from_str(&line?)?;
        let response = match operation(&store, &ws, &command) {
            Ok(value) => json!({"ok": value}),
            Err(err) => json!({"error": err.to_string()}),
        };
        writeln!(output, "{response}")?;
        output.flush()?;
    }
    Ok(())
}
