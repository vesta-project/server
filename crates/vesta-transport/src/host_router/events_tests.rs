//! Step 5 on the wire: `GET /v1/events`. A Host with one inert fixture
//! server, its owner, a delegated viewer and a stranger. Nothing here starts
//! Minecraft. Waits are bounded by deadlines and never by fixed sleeps that
//! a slow machine could outrun.
use super::*;

/// One SSE response read over its own TLS connection, chunk by chunk.
struct Sse {
    wire: Wire,
    buffer: String,
    /// Everything received, to check that no credential was ever sent.
    seen: String,
}
#[derive(Debug)]
struct Frame {
    id: String,
    event: String,
    data: Value,
}
impl Sse {
    fn open(address: SocketAddr, auth: &str, last_event_id: Option<&str>) -> (u16, Self) {
        let mut wire = Wire::connect(address);
        let resume = last_event_id
            .map(|id| format!("Last-Event-ID: {id}\r\n"))
            .unwrap_or_default();
        write!(
            wire.0.get_mut(),
            "GET /v1/events HTTP/1.1\r\nHost: localhost\r\nAuthorization: {auth}\r\nAccept: text/event-stream\r\n{resume}\r\n"
        )
        .unwrap();
        wire.0.get_mut().flush().unwrap();
        let mut line = String::new();
        wire.0.read_line(&mut line).unwrap();
        let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        let mut length = None;
        loop {
            line.clear();
            wire.0.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    length = v.trim().parse::<usize>().ok();
                }
                wire.3.insert(
                    http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    http::HeaderValue::from_str(v.trim()).unwrap(),
                );
            }
        }
        let mut seen = String::new();
        if let Some(length) = length {
            let mut body = vec![0; length];
            wire.0.read_exact(&mut body).unwrap();
            seen = String::from_utf8_lossy(&body).into_owned();
        }
        (
            status,
            Self {
                wire,
                buffer: String::new(),
                seen,
            },
        )
    }
    /// The next event, or `None` once the server ends the response or the
    /// connection goes quiet past the socket's read timeout.
    fn next(&mut self) -> Option<Frame> {
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let block: String = self.buffer.drain(..end + 2).collect();
                let mut frame = Frame {
                    id: String::new(),
                    event: String::new(),
                    data: Value::Null,
                };
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("id: ") {
                        frame.id = v.to_owned();
                    } else if let Some(v) = line.strip_prefix("event: ") {
                        frame.event = v.to_owned();
                    } else if let Some(v) = line.strip_prefix("data: ") {
                        frame.data = serde_json::from_str(v).unwrap();
                    }
                }
                return Some(frame);
            }
            let mut size = String::new();
            if self.wire.0.read_line(&mut size).ok()? == 0 {
                return None;
            }
            let size = usize::from_str_radix(size.trim(), 16).ok()?;
            if size == 0 {
                return None;
            }
            let mut chunk = vec![0; size + 2];
            self.wire.0.read_exact(&mut chunk).ok()?;
            let text = String::from_utf8_lossy(&chunk[..size]).into_owned();
            self.seen.push_str(&text);
            self.buffer.push_str(&text);
        }
    }
    /// The next event that is not a keep-alive and passes `want`, within `limit`.
    fn until(&mut self, limit: Duration, mut want: impl FnMut(&Frame) -> bool) -> Frame {
        let until = std::time::Instant::now() + limit;
        loop {
            assert!(
                std::time::Instant::now() < until,
                "no matching event in time"
            );
            let frame = self.next().expect("the stream ended");
            if frame.event != "keepalive" && want(&frame) {
                return frame;
            }
        }
    }
    /// The next event that is not a keep-alive.
    fn event(&mut self) -> Frame {
        self.until(Duration::from_secs(30), |_| true)
    }
}

fn register(state: &HostState, owner: Uuid, name: &str, port: u16) -> Uuid {
    let id = Uuid::new_v4();
    state
        .register_server(
            Actor::Account(owner),
            &ServerEntry {
                server_id: id,
                name: name.into(),
                game_port: port,
                state: ServerState::Stopped,
                visibility: Visibility::Private,
            },
            state.snapshot().unwrap().revision,
        )
        .unwrap();
    id
}

fn grant(state: &HostState, owner: Uuid, server: Uuid, member: Uuid, role: Option<ServerRole>) {
    state
        .set_server_role(
            Actor::Account(owner),
            server,
            member,
            role,
            state.snapshot().unwrap().revision,
        )
        .unwrap();
}

#[test]
fn host_events_stream_cards_resources_resume_and_authority() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    let state =
        HostState::open(base.join("host-state"), Arc::new(vesta_state::SystemClock)).unwrap();
    let host = state.snapshot().unwrap().host_id;
    let owner_account = Uuid::new_v4();
    let owner_key = Ed25519KeyPair::from_seed_unchecked(&[81; 32]).unwrap();
    let owner_device = state
        .claim(
            owner_account,
            "Owner",
            owner_key.public_key().as_ref().try_into().unwrap(),
        )
        .unwrap();
    let enroll = |seed: u8, name: &str| {
        let account = Uuid::new_v4();
        let key = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
        let device = state
            .write(|c| {
                HostState::enroll_device_in(
                    c,
                    account,
                    name,
                    key.public_key().as_ref().try_into().unwrap(),
                    state.now_ms(),
                )
            })
            .unwrap();
        (account, key, device)
    };
    let (member_account, member_key, member_device) = enroll(82, "Member");
    let (_, stranger_key, stranger_device) = enroll(83, "Stranger");
    let shared = register(&state, owner_account, "Shared", 25565);
    grant(
        &state,
        owner_account,
        shared,
        member_account,
        Some(ServerRole::Viewer),
    );
    let identity = Arc::new(HostIdentity::new(state.clone()).unwrap());
    let router = HostRouter::new(
        identity,
        "Test machine".into(),
        Arc::new(FolderBrowser::new(vec![], vec![base.join("host-state")]).unwrap()),
    );
    let events = router.events.clone();
    router.add_worker(Arc::new(fixture_worker(base, host, shared).handle()));
    let transport = Transport::start_host(router, &fixture_listener(base)).unwrap();
    let address = transport.local_addr();
    let mut wire = Wire::connect(address);
    let owner = format!(
        "Bearer {}",
        session(&mut wire, host, owner_device.device_id, &owner_key)
    );
    let member = format!(
        "Bearer {}",
        session(&mut wire, host, member_device.device_id, &member_key)
    );
    let stranger = format!(
        "Bearer {}",
        session(&mut wire, host, stranger_device.device_id, &stranger_key)
    );
    let quick = Duration::from_secs(20);

    // Advertised; one method; a session is required.
    let (_, info) = wire.request("GET", "/v1/host", Value::Null, Some(&owner));
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("host-events-v1"))
    );
    let (status, _, _) = wire.raw(
        "POST",
        "/v1/events",
        &format!("Authorization: {owner}\r\n"),
        b"",
    );
    assert_eq!(status, 405);
    assert_eq!(wire.3["allow"], "GET");
    drop(wire);
    let (status, refused) = Sse::open(address, "Bearer nope", None);
    assert_eq!(status, 401);
    assert!(refused.seen.contains("invalid_session"), "{}", refused.seen);

    // Subscribe first, then read the snapshot: nothing between them is lost.
    let (status, mut owner_stream) = Sse::open(address, &owner, None);
    assert_eq!(status, 200);
    assert_eq!(
        owner_stream.wire.3["content-type"],
        "text/event-stream; charset=utf-8"
    );
    let ready = owner_stream.event();
    assert_eq!(
        (ready.event.as_str(), &ready.data),
        ("ready", &json!({"resumed": false}))
    );
    let (status, mut member_stream) = Sse::open(address, &member, None);
    assert_eq!(status, 200);
    assert_eq!(member_stream.event().event, "ready");
    let (status, mut stranger_stream) = Sse::open(address, &stranger, None);
    assert_eq!(status, 200);
    assert_eq!(stranger_stream.event().event, "ready");
    // A change made while the caller reads its snapshot still arrives.
    let private = register(&state, owner_account, "Private", 25566);
    let mut snapshot = Wire::connect(address);
    let (status, cards) = snapshot.request("GET", "/v1/servers", Value::Null, Some(&owner));
    assert_eq!(status, 200, "{cards}");
    let added = owner_stream.until(quick, |f| f.event == "server.added");
    assert_eq!(added.data, json!({"serverId": private, "name": "Private"}));
    assert!(!added.id.is_empty());

    // Renaming through the API: the card (`server.state`, from the shared
    // sampler) and an `appearance` invalidation, for whoever may see them.
    let appearance = format!("/v1/servers/{shared}/appearance");
    let mut call = Wire::connect(address);
    let (status, doc) = call.request("GET", &appearance, Value::Null, Some(&owner));
    assert_eq!(status, 200, "{doc}");
    let (status, bytes, _) = call.raw(
        "PATCH",
        &appearance,
        &format!(
            "Authorization: {owner}\r\nContent-Type: application/json\r\nIf-Match: \"{}\"\r\n",
            doc["revision"].as_str().unwrap()
        ),
        br#"{"name":"Renamed"}"#,
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    drop(call);
    for stream in [&mut owner_stream, &mut member_stream] {
        let (mut card, mut changed) = (None, None);
        stream.until(quick, |f| {
            if f.event == "server.state" && f.data["name"] == "Renamed" {
                card = Some(f.data.clone());
            }
            if f.event == "resource.changed" && f.data["resource"] == "appearance" {
                changed = Some(f.data.clone());
            }
            card.is_some() && changed.is_some()
        });
        let card = card.unwrap();
        assert_eq!(card["serverId"], json!(shared));
        assert!(card["revision"].is_string());
        assert!(card["players"].is_object());
        assert_eq!(card["state"], "stopped");
        assert_eq!(changed.unwrap()["serverId"], json!(shared));
    }

    // A file written through the API invalidates `files` (status.view callers).
    std::fs::create_dir_all(base.join("game/notes")).unwrap();
    let mut call = Wire::connect(address);
    let (status, bytes, _) = call.raw(
        "PUT",
        &format!("/v1/servers/{shared}/files/content?path=notes%2Fevents.txt"),
        &format!(
            "Authorization: {owner}\r\nIf-None-Match: *\r\nIdempotency-Key: events-test-file-0001\r\n"
        ),
        b"hello",
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let files = |f: &Frame| f.event == "resource.changed" && f.data["resource"] == "files";
    let changed = owner_stream.until(quick, files);
    assert_eq!(changed.data["serverId"], json!(shared));
    let changed = member_stream.until(quick, files);

    // Resume within replay: what happened while away, then `ready`.
    let resume_from = changed.id.clone();
    drop(owner_stream);
    let passes = events.passes();
    let later = register(&state, owner_account, "Later", 25567);
    // The member's cursor resumes the member's view: `Later` is not theirs.
    grant(
        &state,
        owner_account,
        later,
        member_account,
        Some(ServerRole::PackUser),
    );
    let next = member_stream.until(quick, |f| f.event == "server.added");
    assert_eq!(next.data["serverId"], json!(later));
    // The member never saw anything about `Private`.
    assert!(!member_stream.seen.contains(&private.to_string()));
    // Two whole sampler passes since: the registry's own event is in the ring.
    let until = std::time::Instant::now() + quick;
    while events.passes() < passes + 2 {
        assert!(std::time::Instant::now() < until, "the sampler stalled");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(member_stream);
    let (status, mut resumed) = Sse::open(address, &member, Some(&resume_from));
    assert_eq!(status, 200);
    let mut replayed = Vec::new();
    let ready = resumed.until(quick, |f| {
        replayed.push((f.event.clone(), f.data.clone()));
        f.event == "ready"
    });
    // Replay comes before `ready` and holds only what the member may see.
    assert!(
        replayed
            .iter()
            .any(|(e, d)| e == "server.added" && d["serverId"] == json!(later)),
        "{replayed:?}"
    );
    assert!(
        replayed
            .iter()
            .all(|(_, d)| d["serverId"] != json!(private)),
        "{replayed:?}"
    );
    assert_eq!(ready.data, json!({"resumed": true}));

    // An old epoch, a cursor of another device, or garbage: `reset`.
    for cursor in [
        "0123456789abcdef.1.00000000",
        resume_from.as_str(),
        "nonsense",
    ] {
        let auth = if cursor == resume_from {
            &owner
        } else {
            &member
        };
        let (status, mut stream) = Sse::open(address, auth, Some(cursor));
        assert_eq!(status, 200);
        let reset = stream.event();
        assert_eq!(reset.event, "reset", "{cursor}");
        assert!(
            matches!(reset.data["reason"].as_str(), Some("restart" | "cursor")),
            "{reset:?}"
        );
    }

    // Demotion mid-stream: losing a server is told for this caller, and
    // nothing about it follows.
    grant(&state, owner_account, shared, member_account, None);
    let gone = resumed.until(quick, |f| f.event == "server.removed");
    assert_eq!(gone.data["serverId"], json!(shared));
    // Revocation mid-stream closes it promptly.
    let revoked_at = std::time::Instant::now();
    state
        .revoke_device(Actor::Account(owner_account), member_device.device_id)
        .unwrap();
    loop {
        match resumed.next() {
            None => break,
            Some(frame) => assert!(
                matches!(
                    frame.event.as_str(),
                    "keepalive" | "server.state" | "server.removed" | "reset"
                ),
                "delivered after revocation: {frame:?}"
            ),
        }
        assert!(
            revoked_at.elapsed() < quick,
            "the stream outlived its device"
        );
    }
    assert!(revoked_at.elapsed() < Duration::from_secs(10));

    // The stranger saw no server event at all.
    let (status, mut owner_again) = Sse::open(address, &owner, None);
    assert_eq!(status, 200);
    assert_eq!(owner_again.event().event, "ready");
    // Nudge one more owner-visible change so the stranger stream has had time
    // to receive anything it would have been sent.
    let last = register(&state, owner_account, "Last", 25568);
    owner_again.until(quick, |f| {
        f.event == "server.added" && f.data["serverId"] == json!(last)
    });
    drop(owner_again);
    drop(snapshot);
    drop(call);
    // Disconnect after admission releases the stream: a device may hold 4
    // (the stranger already has one open).
    let streams: Vec<_> = (0..3)
        .map(|_| {
            let (status, mut stream) = Sse::open(address, &stranger, None);
            assert_eq!(status, 200);
            assert_eq!(stream.event().event, "ready");
            stream
        })
        .collect();
    let (status, busy) = Sse::open(address, &stranger, None);
    assert_eq!(status, 503, "{}", busy.seen);
    assert!(busy.seen.contains("events_busy"));
    drop(streams);
    let until = std::time::Instant::now() + quick;
    loop {
        let (status, mut stream) = Sse::open(address, &stranger, None);
        if status == 200 {
            assert_eq!(stream.event().event, "ready");
            break;
        }
        assert_eq!(status, 503);
        assert!(
            std::time::Instant::now() < until,
            "closed streams kept their permits"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // Whatever reached the stranger: no server, operation or resource events.
    // (The stranger stream is still open; collect what it has without waiting.)
    stranger_stream
        .wire
        .0
        .get_ref()
        .sock
        .set_read_timeout(Some(Duration::from_millis(1500)))
        .unwrap();
    while let Some(frame) = stranger_stream.next() {
        assert!(
            matches!(frame.event.as_str(), "keepalive" | "ready" | "host.update"),
            "stranger saw {frame:?}"
        );
    }
    // No credential appears in any payload.
    let tokens = [&owner, &member, &stranger].map(|t| t.trim_start_matches("Bearer ").to_owned());
    for text in [&resumed.seen, &stranger_stream.seen] {
        for token in &tokens {
            assert!(!text.contains(token.as_str()));
        }
        for word in ["session", "token", "secret", "password", "signature"] {
            assert!(
                !text.to_ascii_lowercase().contains(word),
                "{word} in {text}"
            );
        }
    }
    assert!(events.passes() > 0);
    // Logging out closes the session's stream now.
    let (status, mut owner_last) = Sse::open(address, &owner, None);
    assert_eq!(status, 200);
    assert_eq!(owner_last.event().event, "ready");
    let mut wire = Wire::connect(address);
    let (status, _) = wire.request(
        "DELETE",
        "/v1/host/sessions/current",
        Value::Null,
        Some(&owner),
    );
    assert_eq!(status, 204);
    let logged_out = std::time::Instant::now();
    while let Some(frame) = owner_last.next() {
        assert_eq!(
            frame.event, "keepalive",
            "delivered after logout: {frame:?}"
        );
    }
    assert!(logged_out.elapsed() < Duration::from_secs(5));
}
