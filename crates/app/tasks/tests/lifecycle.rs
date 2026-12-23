//! Which requests a lifecycle allows, over every short event sequence.

use covalence_app_tasks::{
    Record, SandboxId, TaskId, Timestamp,
    event::{Admission, Conflict, Event, Goal, Lifecycle, Reason, Service, State, Transport, View},
};
use covalence_lib_dasl::Value;

fn link<T: TryFrom<covalence_app_tasks::Link>>(seed: i64) -> T {
    let Ok(link) = Value::Integer(seed).cid().unwrap().try_into() else {
        panic!("expected a DRISL link")
    };
    link
}

fn expiry() -> Timestamp {
    "2026-01-31T09:30:00Z".parse().unwrap()
}

fn request(state: Goal, expires_at: Option<Timestamp>) -> Event<TaskId> {
    Event::Requested {
        epoch: 0,
        root: link(0),
        state,
        reason: (state == Goal::Closed).then_some(Reason::Stopped),
        expires_at,
    }
}

#[test]
fn initial_generation_keeps_the_rules() {
    let goals = [Goal::Ready, Goal::Suspended, Goal::Closed];
    let mut events = vec![Event::Linked { item: link(1) }];
    for state in goals {
        events.push(Event::Settled { epoch: 0, state });
        events.push(request(state, None));
        events.push(request(state, Some(expiry())));
    }
    let mut frontier = vec![Lifecycle::<TaskId>::new(link(0))];
    let mut seen = Vec::new();
    while let Some(before) = frontier.pop() {
        if seen.contains(&before) {
            continue;
        }
        for event in &events {
            let mut after = before.clone();
            let applied = after.apply(event);
            if applied.is_err() {
                assert_eq!(after, before, "a refused event changed the state");
            }
            if before.state() == Some(State::Closed) {
                assert_eq!(after.state(), Some(State::Closed));
            }
            if let Some(expires_at) = before.expires_at() {
                assert_eq!(after.expires_at(), Some(expires_at));
            }
            match event {
                // The provider only confirms what was asked for.
                Event::Settled { state, .. } => {
                    let pending = before.requested() == Some(*state) && !before.is_settled();
                    assert_eq!(applied.is_ok(), pending);
                }
                Event::Renewed { .. } | Event::Began { .. } | Event::Finished { .. } => {
                    unreachable!()
                }
                Event::Linked { .. } => {
                    assert_eq!(applied.is_ok(), before.state() == Some(State::Ready));
                }
                Event::Requested { state, .. } => {
                    if applied.is_ok() && before.admit(*state) == Ok(Admission::Repeat) {
                        assert_eq!(after, before);
                    }
                }
            }
            frontier.push(after);
        }
        seen.push(before);
    }
    // Not started, then each of three goals, pending or settled, with and
    // without an item. Initial launch cannot be pending with an item.
    assert_eq!(seen.len(), 12);
}

#[test]
fn only_closing_overtakes_a_pending_request() {
    let mut task = Lifecycle::<TaskId>::new(link(0));
    assert_eq!(task.admit(Goal::Suspended), Err(Conflict::NotStarted));
    assert_eq!(
        task.apply(&request(Goal::Ready, None)),
        Err(Conflict::NotStarted)
    );
    task.apply(&request(Goal::Ready, Some(expiry()))).unwrap();
    assert_eq!(task.admit(Goal::Ready), Ok(Admission::Repeat));
    assert_eq!(
        task.admit(Goal::Suspended),
        Err(Conflict::Pending {
            pending: Goal::Ready
        })
    );
    assert_eq!(task.admit(Goal::Closed), Ok(Admission::New));
    task.apply(&Event::Settled {
        epoch: 0,
        state: Goal::Ready,
    })
    .unwrap();
    task.apply(&request(Goal::Suspended, None)).unwrap();
    task.apply(&request(Goal::Closed, None)).unwrap();
    assert_eq!(task.reason(), Some(Reason::Stopped));
    assert_eq!(task.admit(Goal::Ready), Err(Conflict::Closed));
    let late = Event::Settled {
        epoch: 0,
        state: Goal::Suspended,
    };
    assert_eq!(
        task.apply(&late),
        Err(Conflict::NotPending {
            state: Goal::Suspended
        })
    );

    let other = Event::Requested {
        epoch: 0,
        root: link(9),
        state: Goal::Closed,
        reason: Some(Reason::Lost),
        expires_at: None,
    };
    assert_eq!(task.apply(&other), Err(Conflict::Root));
}

#[test]
fn events_need_a_reason_exactly_when_closing() {
    let event = |state, reason| Event::<TaskId>::Requested {
        epoch: 0,
        root: link(0),
        state,
        reason,
        expires_at: None,
    };
    assert!(event(Goal::Closed, None).encode().is_err());
    assert!(event(Goal::Ready, Some(Reason::Lost)).encode().is_err());
    assert!(event(Goal::Closed, Some(Reason::Lost)).encode().is_ok());
}

#[test]
fn views_are_strict_json() {
    let view = View::<SandboxId> {
        id: link(0),
        state: State::Queued,
        expires_at: expiry(),
        can_suspend: false,
        services: vec![Service {
            name: "acp".into(),
            transports: vec![
                Transport::WEB_TRANSPORT,
                Transport::WEB_SOCKET,
                Transport::new("webrtc"),
            ],
        }],
        head: link(1),
        position: 7.try_into().unwrap(),
    };
    let json = serde_json::to_value(&view).unwrap();
    let expected = serde_json::json!({
        "id": view.id.to_string(),
        "state": "queued",
        "expiresAt": "2026-01-31T09:30:00Z",
        "canSuspend": false,
        "services": [{"name": "acp", "transports": ["wt", "ws", "webrtc"]}],
        "head": view.head.to_string(),
        "position": 7,
    });
    assert_eq!(json, expected);
    assert_eq!(
        serde_json::from_value::<View<SandboxId>>(json.clone()).unwrap(),
        view
    );
    for (key, bad) in [
        ("extra", serde_json::json!(1)),
        ("position", serde_json::json!(0)),
        ("expiresAt", serde_json::json!("2026-02-31T09:30:00Z")),
        ("head", serde_json::json!("bafy")),
        ("state", serde_json::json!("Queued")),
    ] {
        let mut json = json.clone();
        json[key] = bad;
        assert!(
            serde_json::from_value::<View<SandboxId>>(json).is_err(),
            "{key}"
        );
    }
}

#[test]
#[cfg(feature = "history")]
fn index_replays_turns_renewals_and_multiple_wakes() {
    use covalence_app_tasks::history::History;
    use covalence_cas_history::events::EventIndex;
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_trait::Cas;

    let store = MemoryCas::default().into_dyn();
    let root: TaskId = link(0);
    let mut log = History::open(store.clone(), root, None).unwrap();
    for epoch in 0..3 {
        let command = |state| Event::Requested {
            root,
            epoch,
            state,
            reason: None,
            expires_at: (epoch == 0 && state == Goal::Ready).then(expiry),
        };
        log.append(&command(Goal::Ready)).unwrap();
        if epoch > 0 {
            assert!(
                log.append(&Event::Settled {
                    state: Goal::Ready,
                    epoch: epoch - 1
                })
                .is_err()
            );
        }
        log.append(&Event::Settled {
            state: Goal::Ready,
            epoch,
        })
        .unwrap();
        let turn = (epoch + 1).try_into().unwrap();
        let before = log
            .append(&Event::Began {
                turn,
                input: link(1),
            })
            .unwrap();
        assert!(log.append(&command(Goal::Suspended)).is_err());
        assert!(
            log.append(&Event::Began {
                turn,
                input: link(2)
            })
            .is_err()
        );
        assert_eq!(log.index().root(), before);
        log.append(&Event::Finished {
            turn,
            output: Some(link(3)),
        })
        .unwrap();
        log.append(&command(Goal::Suspended)).unwrap();
        log.append(&Event::Settled {
            state: Goal::Suspended,
            epoch,
        })
        .unwrap();
    }
    let until = "2027-02-01T00:00:00Z".parse().unwrap();
    let head = log.append(&Event::Renewed { expires_at: until }).unwrap();
    assert!(
        log.append(&Event::Renewed {
            expires_at: expiry()
        })
        .is_err()
    );
    assert!(History::<TaskId>::open(store.clone(), link(7), Some(head)).is_err());
    let replayed = History::open(store, root, Some(head)).unwrap();
    assert_eq!(replayed.index().position(), 19);
    assert_eq!(replayed.lifecycle().turns(), 3);
    assert_eq!(replayed.lifecycle().expires_at(), Some(until));
    assert_eq!(replayed.lifecycle(), log.lifecycle());
}
