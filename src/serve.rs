//! `--serve ADDR`: run the SIL headless and bridge it to other programs over WebSocket.
//!
//! The simulation and its real-time pacing stay on this host, so a client only sees board state and sends inputs.
//!
//! Server → client, about 30 times a second:
//!   {"red":b,"green":b,"blue":b,"t":ns,"status":s,"running":b,"sw":[b,b],"rv1":n,"can":[new lines]}
//! Client → server:
//!   {"cmd":"run"|"stop"|"step"}
//!   {"drive":"part:SW1"|"part:SW2"|"part:RV1","value":n}

use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};
use tungstenite::{Message, WebSocket};

use crate::{CanBind, Session, Setup};

pub fn serve(addr: &str, elf: PathBuf, can: CanBind) -> std::io::Result<()> {
    let session = Arc::new(Session::start(Setup {
        elf,
        can,
        gdb: None,
        snoop: None,
        attach: None,
        // Where the slider of the page starts.
        rv1: 2048,
        debugger: None,
    }));
    let listener = TcpListener::bind(addr)?;
    eprintln!("SIL bridge listening on ws://{}", listener.local_addr()?);
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let session = Arc::clone(&session);
        thread::spawn(move || {
            let peer = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
            match tungstenite::accept(stream) {
                Ok(ws) => {
                    eprintln!("browser connected: {peer}");
                    client(ws, &session);
                    eprintln!("browser left: {peer}");
                }
                Err(e) => eprintln!("websocket handshake from {peer} failed: {e}"),
            }
        });
    }
    Ok(())
}

fn client(mut ws: WebSocket<TcpStream>, session: &Session) {
    let _ = ws.get_ref().set_read_timeout(Some(Duration::from_millis(33)));
    let mut can_seen = 0usize;
    loop {
        match ws.read() {
            Ok(Message::Text(text)) => {
                if let Ok(msg) = serde_json::from_str::<Value>(&text) {
                    command(session, &msg);
                }
            }
            Ok(Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return,
        }
        let state = {
            let b = session.board.lock().expect("board lock");
            can_seen = can_seen.min(b.can.len());
            let can = &b.can[can_seen..];
            can_seen = b.can.len();
            json!({
                "red": b.red, "green": b.green, "blue": b.blue, "t": b.t,
                "status": b.status, "running": session.ctrl.running(),
                "sw": b.sw, "rv1": b.rv1, "can": can,
            })
        };
        if ws.send(Message::text(state.to_string())).is_err() {
            return;
        }
    }
}

fn command(session: &Session, msg: &Value) {
    let ctrl = &session.ctrl;
    match msg.get("cmd").and_then(Value::as_str) {
        Some("run") => ctrl.update(|s| s.running = true),
        Some("stop") => ctrl.update(|s| {
            s.running = false;
            s.steps = 0;
        }),
        Some("step") => ctrl.update(|s| s.steps += 1),
        _ => {}
    }
    let (Some(id), Some(value)) = (
        msg.get("drive").and_then(Value::as_str),
        msg.get("value").and_then(Value::as_u64),
    ) else {
        return;
    };
    let value = value.min(4095) as u32;
    {
        let mut b = session.board.lock().expect("board lock");
        match id {
            "part:SW1" => b.sw[0] = value != 0,
            "part:SW2" => b.sw[1] = value != 0,
            "part:RV1" => b.rv1 = value as u16,
            _ => return,
        }
    }
    ctrl.drive(id, value);
}
