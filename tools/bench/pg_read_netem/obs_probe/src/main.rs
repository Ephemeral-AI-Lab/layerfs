use layerfs_history::WorkspaceId;
use layerfs_protocol::{
    daemon::{Answer, Call, MountPlace, Reply, Request, UnmountControl, WorkspaceToken},
    duplex::{self, Connection},
    sdk::SdkValue,
};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn hex_to_32(s: &str) -> Result<[u8; 32], String> {
    let bytes = s.as_bytes();
    if bytes.len() != 64 {
        return Err(format!("expected 64 hex chars, got {}", bytes.len()));
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = (bytes[2 * i] as char).to_digit(16).ok_or("bad hex")?;
        let lo = (bytes[2 * i + 1] as char).to_digit(16).ok_or("bad hex")?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Ok(out)
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn sdk_to_json(v: &SdkValue) -> String {
    match v {
        SdkValue::Null => "null".to_string(),
        SdkValue::Bool(b) => b.to_string(),
        SdkValue::Int(i) => i.to_string(),
        SdkValue::Text(s) => json_escape(s),
        SdkValue::Bytes(b) => json_escape(&to_hex(b)),
        SdkValue::List(items) => {
            let parts: Vec<String> = items.iter().map(sdk_to_json).collect();
            format!("[{}]", parts.join(","))
        }
        SdkValue::Map(entries) => {
            let parts: Vec<String> = entries
                .iter()
                .map(|(k, v)| format!("{}:{}", json_escape(k), sdk_to_json(v)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

fn fresh_scope() -> [u8; 32] {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut scope = [0u8; 32];
    scope[..16].copy_from_slice(&nanos.to_be_bytes());
    scope[16..20].copy_from_slice(&std::process::id().to_be_bytes());
    scope[31] = 1;
    scope
}

fn connect(endpoint_s: &str, secret_hex: &str, peer_hex: &str) -> Result<Connection, String> {
    let endpoint: SocketAddr = endpoint_s
        .parse()
        .map_err(|e: std::net::AddrParseError| e.to_string())?;
    let secret = hex_to_32(secret_hex)?;
    let peer = hex_to_32(peer_hex)?;
    let socket =
        TcpStream::connect_timeout(&endpoint, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    socket.set_read_timeout(Some(Duration::from_secs(60))).ok();
    socket.set_write_timeout(Some(Duration::from_secs(60))).ok();
    duplex::initiate(socket, &secret, peer).map_err(|e| format!("{e:?}"))
}

fn rpc(conn: &mut Connection, id: u64, request: Request) -> Reply {
    let call = Call { id, request };
    let rec = call.encode().expect("encode call");
    conn.send.send(&rec).expect("send call");
    let raw = conn.receive.receive().expect("recv answer");
    let ans = Answer::decode(raw).expect("decode answer");
    assert_eq!(ans.id, id);
    ans.reply
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        eprintln!("usage: obs_probe <mount|status|unmount> <endpoint> <secret_hex> <peer_hex> ...");
        std::process::exit(2);
    }
    let cmd = args[1].as_str();
    let mut conn = connect(&args[2], &args[3], &args[4]).unwrap_or_else(|e| {
        eprintln!("connect error: {e}");
        std::process::exit(1);
    });

    match cmd {
        "mount" => {
            let project = args[5].clone();
            let branch = args[6].clone();
            let name = args[7].clone();
            let target = args[8].clone();
            let writeback = args.iter().any(|a| a == "--writeback");
            let mut ws_bytes = fresh_scope();
            ws_bytes[0] ^= 0x5a;
            let workspace = WorkspaceId::from_authority(ws_bytes).unwrap();
            let bind_reply = rpc(
                &mut conn,
                1,
                Request::Observed {
                    scope: fresh_scope(),
                    traced: true,
                    request: Box::new(Request::MountNamedPlaced {
                        workspace,
                        project,
                        branch,
                        place: MountPlace {
                            sandbox: Some("host".into()),
                            machine: Some("linux-host".into()),
                            generation: None,
                            machine_incarnation: None,
                        },
                    }),
                },
            );
            let (token, bind_tel) = match bind_reply {
                Reply::Observed { reply, telemetry } => match *reply {
                    Reply::Bound { token, .. } => (token, telemetry),
                    other => panic!("unexpected inner bind reply: {other:?}"),
                },
                other => panic!("unexpected bind reply: {other:?}"),
            };

            let attach_reply = rpc(
                &mut conn,
                2,
                Request::Observed {
                    scope: fresh_scope(),
                    traced: true,
                    request: Box::new(Request::AttachWith {
                        token: token.clone(),
                        writeback,
                        name: Some(name),
                        target: Some(target),
                        allow_other: false,
                    }),
                },
            );
            let (mount_path, attach_tel) = match attach_reply {
                Reply::Observed { reply, telemetry } => match *reply {
                    Reply::Ready(ready) => (ready.directory, telemetry),
                    other => panic!("unexpected inner attach reply: {other:?}"),
                },
                other => panic!("unexpected attach reply: {other:?}"),
            };

            let out = SdkValue::map([
                (
                    "workspace_id",
                    SdkValue::text(to_hex(&token.workspace.to_bytes())),
                ),
                ("namespace", SdkValue::Int(token.namespace)),
                ("path", SdkValue::text(mount_path)),
                ("bind_telemetry", bind_tel),
                ("attach_telemetry", attach_tel),
            ]);
            println!("{}", sdk_to_json(&out));
        }
        "status" => {
            let ws = WorkspaceId::from_authority(hex_to_32(&args[5]).unwrap()).unwrap();
            let ns: i64 = args[6].parse().unwrap();
            let reply = rpc(
                &mut conn,
                1,
                Request::Observed {
                    scope: fresh_scope(),
                    traced: true,
                    request: Box::new(Request::Status(WorkspaceToken {
                        workspace: ws,
                        namespace: ns,
                    })),
                },
            );
            let tel = match reply {
                Reply::Observed { telemetry, .. } => telemetry,
                other => panic!("unexpected status reply: {other:?}"),
            };
            println!("{}", sdk_to_json(&tel));
        }
        "unmount" => {
            let ws = WorkspaceId::from_authority(hex_to_32(&args[5]).unwrap()).unwrap();
            let ns: i64 = args[6].parse().unwrap();
            let discard = args.iter().any(|a| a == "--discard");
            let reply = rpc(
                &mut conn,
                1,
                Request::Observed {
                    scope: fresh_scope(),
                    traced: true,
                    request: Box::new(Request::Unmount(UnmountControl {
                        token: WorkspaceToken {
                            workspace: ws,
                            namespace: ns,
                        },
                        discard,
                    })),
                },
            );
            let tel = match reply {
                Reply::Observed { telemetry, .. } => telemetry,
                other => panic!("unexpected unmount reply: {other:?}"),
            };
            println!("{}", sdk_to_json(&tel));
        }
        _ => std::process::exit(2),
    }
}
