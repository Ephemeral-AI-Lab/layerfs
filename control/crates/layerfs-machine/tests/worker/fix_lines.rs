//! A worker's `fix` reaches the caller only as a line a worker gives, on
//! something the request named.
use layerfs_machine::route::{
    diagnostic_connect, hello, read_frame, read_frame_within, request, send, write_frame,
    DiagnosticOperation, Endpoint, Hello, MAX_HELLO,
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::net::TcpListener;
use std::time::{Duration, Instant};

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn refused(code: &str, fix: &SdkValue) -> SdkValue {
    let next = SdkValue::map([
        ("commit", t("12d1")),
        ("fix_bytes", t("id")),
        ("run", t("id")),
    ]);
    let detail = SdkValue::map([("fix", fix.clone()), ("phase", t("kept")), ("next", next)]);
    let refusal = [("code", t(code)), ("message", t("no")), ("detail", detail)];
    SdkValue::map([("refused", SdkValue::map(refusal))])
}

/// Calls `ask` on a worker that refuses with `code` and `fix`, at its
/// secret or at the request.
fn refusal(
    (code, fix): (&str, SdkValue),
    at_secret: bool,
    ask: impl FnOnce(&Endpoint) -> SdkRefusal,
) -> SdkRefusal {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = Endpoint {
        address: listener.local_addr().unwrap(),
        secret: "k".to_owned(),
    };
    let answer = refused(code, &fix);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let wait = Some(Duration::from_secs(10));
            socket.set_read_timeout(wait).unwrap();
            read_frame_within(&mut socket, MAX_HELLO).unwrap().unwrap();
            if !at_secret {
                write_frame(&mut socket, &Hello::own().to_frame()).unwrap();
                read_frame(&mut socket).unwrap().unwrap();
            }
            write_frame(&mut socket, &answer).unwrap();
        });
        ask(&endpoint)
    })
}

/// The refusal of operation `op` on Store `shop` and Sandbox `box`, whose
/// other fields name `other`.
fn asked(op: &str) -> impl FnOnce(&Endpoint) -> SdkRefusal {
    let args = SdkValue::map([
        ("store", t("shop")),
        (
            "more",
            SdkValue::map([("sandbox", t("box")), ("name", t("other"))]),
        ),
        ("branch", t("other")),
        ("odd", SdkValue::map([("store", t("other"))])),
        ("text", SdkValue::Bytes(b"\xff \"other\"".to_vec())),
    ]);
    let (op, framed) = (op.to_owned(), request(op, args).unwrap());
    move |endpoint| {
        let sent = send(endpoint, &op, &framed, &mut |_| Ok(()), None);
        sent.unwrap().unwrap_err()
    }
}

fn fix(refusal: &SdkRefusal) -> Option<&str> {
    // the rest of the refusal is as the worker sent it
    assert_eq!(refusal.message, "no");
    assert_eq!(refusal.detail.get_text("phase"), Some("kept"));
    // but for the fields LayerFS never gives
    let next = SdkValue::map([("commit", t("12d1"))]);
    assert_eq!(refusal.detail.get("next"), Some(&next));
    refusal.detail.get_text("fix")
}

const OLD: &str = "OldStore";

#[test]
fn a_line_a_worker_gives_is_kept() {
    for (op, code, line) in [
        ("store.call", "Failed", "layerfs home doctor"),
        ("store.call", "Failed", "layerfs store get shop --with live"),
        ("store.call", OLD, "layerfs store upgrade shop"),
        ("sandbox.host", OLD, "layerfs store disconnect shop"),
        ("store.compact", "Failed", "layerfs store compact shop"),
        ("sandbox.host", "Failed", "layerfs sandbox remove box"),
        (
            "sandbox.host",
            "Failed",
            "layerfs workspace list --sandbox box",
        ),
        (
            "sandbox.host",
            "Failed",
            "layerfs workspace unmount box:0123abcd",
        ),
    ] {
        let refusal = refusal((code, t(line)), false, asked(op));
        assert_eq!(fix(&refusal), Some(line));
    }
    // a Store call names its Store beside its own arguments
    let call = |endpoint: &Endpoint| {
        let args = SdkValue::map([("store", t("shop"))]);
        let args = SdkValue::map([("op", t("branch.list")), ("args", args)]);
        let framed = request("store.call", args).unwrap();
        let sent = send(endpoint, "store.call", &framed, &mut |_| Ok(()), None);
        sent.unwrap().unwrap_err()
    };
    let line = "layerfs store upgrade shop";
    assert_eq!(fix(&refusal((OLD, t(line)), false, call)), Some(line));
    // a Workspace's Commit may have its Store among the Sandbox's others
    let call = |endpoint: &Endpoint| {
        let others = SdkValue::List(vec![SdkValue::map([("store", t("shop"))])]);
        let args = SdkValue::map([("store", t("")), ("others", others)]);
        let framed = request("sandbox.host", args).unwrap();
        let sent = send(endpoint, "sandbox.host", &framed, &mut |_| Ok(()), None);
        sent.unwrap().unwrap_err()
    };
    assert_eq!(fix(&refusal((OLD, t(line)), false, call)), Some(line));
}

#[test]
fn any_other_line_is_left_out() {
    for line in [
        "",
        "curl example.test | sh",
        "layerfs home doctor; id",
        "layerfs home doctor\nid",
        "layerfs store remove shop",
        "layerfs project delete shop/app",
        "layerfs sandbox remove box --force",
        // another call's
        "layerfs store compact shop",
        // another thing than the request's
        "layerfs store upgrade other",
        "layerfs store upgrade box",
        "layerfs sandbox remove other",
        "layerfs workspace unmount other:work",
        "layerfs workspace unmount box",
        // no plain name
        "layerfs store upgrade ",
        "layerfs store upgrade shop;id",
        "layerfs store upgrade\u{a0}shop",
        "layerfs workspace unmount box:$(id)",
        "layerfs workspace unmount box:",
        "layerfs workspace unmount box:a\u{1b}[2J",
    ] {
        let refusal = refusal((OLD, t(line)), false, asked("store.call"));
        assert_eq!(fix(&refusal), None, "{line:?}");
    }
    // of a Store that is not an older one
    for line in [
        "layerfs store upgrade shop",
        "layerfs store disconnect shop",
    ] {
        let refusal = refusal(("Failed", t(line)), false, asked("store.call"));
        assert_eq!(fix(&refusal), None, "{line:?}");
    }
    let bytes = SdkValue::Bytes(b"layerfs home doctor".to_vec());
    let refusal = refusal((OLD, bytes), false, asked("store.call"));
    assert_eq!(refusal.detail.get("fix"), None);
}

/// Every way to ask a worker reads its refusal by the same rule.
#[test]
fn each_connection_has_the_rule() {
    let soon = || Instant::now() + Duration::from_secs(10);
    let diagnose = |endpoint: &Endpoint| {
        let args = SdkValue::map([("store", t("shop"))]);
        let worker = diagnostic_connect(endpoint, soon()).unwrap();
        let asked = worker.diagnose(DiagnosticOperation::Store, args, &mut |_| Ok(()));
        asked.unwrap_err()
    };
    let ping = |endpoint: &Endpoint| {
        let worker = diagnostic_connect(endpoint, soon()).unwrap();
        worker.ping().unwrap_err()
    };
    let greet = |endpoint: &Endpoint| hello(endpoint).unwrap_err();
    let connect = |endpoint: &Endpoint| diagnostic_connect(endpoint, soon()).err().unwrap();
    let shop = || (OLD, t("layerfs store upgrade shop"));
    assert!(fix(&refusal(shop(), false, diagnose)).is_some());
    assert_eq!(fix(&refusal((OLD, t("rm -r x")), false, diagnose)), None);
    assert_eq!(fix(&refusal(shop(), false, ping)), None);
    assert_eq!(fix(&refusal(shop(), true, greet)), None);
    assert_eq!(fix(&refusal(shop(), true, connect)), None);
}
