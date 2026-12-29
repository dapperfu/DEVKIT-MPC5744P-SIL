//! The CAN interfaces of the host and the QEMU object that joins one.
//!
//! Linux: SocketCAN. Windows: vcan-rs, whose broker (`vcand`) names the
//! interfaces and whose `vcan-gateway` opens them for QEMU over socketcand.

#[cfg(not(windows))]
pub use linux::*;
#[cfg(windows)]
pub use vcan_rs::*;

#[cfg(not(windows))]
mod linux {
    use std::path::Path;

    pub const KIND: &str = "socketcan";

    /// The CAN interfaces on the host (ARPHRD_CAN is type 280), sorted.
    pub fn ifaces() -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir("/sys/class/net")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                std::fs::read_to_string(e.path().join("type")).is_ok_and(|t| t.trim() == "280")
            })
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// Whether the interface can be opened, or how to get it.
    pub fn check(name: &str) -> Result<(), String> {
        if Path::new("/sys/class/net").join(name).exists() {
            return Ok(());
        }
        Err(format!(
            "CAN interface {name} does not exist; create it with: \
             sudo modprobe vcan && sudo ip link add dev {name} type vcan && sudo ip link set up {name}"
        ))
    }

    /// Whether QEMU can open host interfaces at all: always.
    pub fn ready(_qemu: &Path) -> Result<(), String> {
        Ok(())
    }

    pub fn qemu_object(name: &str) -> String {
        format!("can-host-socketcan,id=canhost0,if={name},canbus=canbus0")
    }
}

#[cfg(windows)]
mod vcan_rs {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::path::Path;
    use std::process::Stdio;
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use crate::link::connect_tcp;

    pub const KIND: &str = "vcan-rs";

    const BROKER: &str = "127.0.0.1:29536";
    const GATEWAY: &str = "127.0.0.1:29537";
    const TIMEOUT: Duration = Duration::from_millis(500);
    /// The window asks on every frame; the broker is asked this often.
    const FRESH: Duration = Duration::from_secs(1);

    /// Interface names with their state, or why the broker did not say.
    type Answer = Result<Vec<(String, String)>, String>;

    struct Cache {
        answer: Option<(Instant, Answer)>,
        asking: bool,
    }

    static CACHE: Mutex<Cache> = Mutex::new(Cache { answer: None, asking: false });

    fn ask() -> Answer {
        let down = |e: std::io::Error| {
            format!(
                "the vcan-rs broker does not answer at {BROKER} ({e}); \
                 start Virtual CAN Manager (vcan-gui), or run: vcanctl up"
            )
        };
        let mut s = connect_tcp(BROKER, TIMEOUT).map_err(down)?;
        s.set_read_timeout(Some(TIMEOUT)).map_err(down)?;
        s.write_all(b"{\"version\":1,\"command\":\"status\"}\n").map_err(down)?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).map_err(down)?;
        parse(&line)
    }

    fn parse(line: &str) -> Answer {
        let msg: Value =
            serde_json::from_str(line).map_err(|e| format!("vcan-rs broker at {BROKER}: {e}"))?;
        let list = msg["result"]["interfaces"]
            .as_array()
            .ok_or_else(|| format!("vcan-rs broker at {BROKER}: {}", line.trim()))?;
        Ok(list
            .iter()
            .filter_map(|i| Some((i["name"].as_str()?.to_string(), i["state"].as_str()?.to_string())))
            .collect())
    }

    /// The last answer. One that is older than FRESH is renewed in the
    /// background, so that the window never waits, except for the first.
    fn cached() -> Answer {
        let mut c = CACHE.lock().expect("vcan-rs cache");
        let Some((at, answer)) = c.answer.clone() else {
            let answer = ask();
            c.answer = Some((Instant::now(), answer.clone()));
            return answer;
        };
        if at.elapsed() > FRESH && !c.asking {
            c.asking = true;
            thread::spawn(|| {
                let answer = ask();
                let mut c = CACHE.lock().expect("vcan-rs cache");
                c.answer = Some((Instant::now(), answer));
                c.asking = false;
            });
        }
        answer
    }

    /// The interfaces of the broker, sorted.
    pub fn ifaces() -> Vec<String> {
        let mut v: Vec<String> = cached().unwrap_or_default().into_iter().map(|i| i.0).collect();
        v.sort();
        v
    }

    /// Whether the interface can be opened, or how to get it.
    pub fn check(name: &str) -> Result<(), String> {
        usable(&cached()?, name)
    }

    fn usable(list: &[(String, String)], name: &str) -> Result<(), String> {
        match list.iter().find(|i| i.0 == name) {
            Some((_, state)) if state == "active" => Ok(()),
            Some((_, state)) => Err(format!(
                "CAN interface {name} is {state} in vcan-rs; start it with: vcanctl start {name}"
            )),
            None => Err(format!(
                "CAN interface {name} does not exist in vcan-rs; \
                 add it in Virtual CAN Manager (vcan-gui) or with vcanctl"
            )),
        }
    }

    /// Whether this QEMU can open interfaces now. QEMU does not start when it
    /// lacks the object or the gateway does not answer, so ask first.
    pub fn ready(qemu: &Path) -> Result<(), String> {
        let greeting = || -> std::io::Result<[u8; 6]> {
            let mut s = connect_tcp(GATEWAY, TIMEOUT)?;
            s.set_read_timeout(Some(TIMEOUT))?;
            let mut hi = [0; 6];
            s.read_exact(&mut hi)?;
            Ok(hi)
        };
        match greeting() {
            Ok(hi) if &hi == b"< hi >" => {}
            Ok(_) => return Err(format!("the server at {GATEWAY} is not vcan-gateway")),
            Err(e) => {
                return Err(format!(
                    "vcan-gateway does not answer at {GATEWAY} ({e}); \
                     start it in Virtual CAN Manager (vcan-gui) under CAN tools, or run: vcan-gateway"
                ))
            }
        }
        let out = crate::win::quiet(&mut std::process::Command::new(qemu))
            .args(["-object", "help"])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{}: {e}", qemu.display()))?;
        if String::from_utf8_lossy(&out.stdout).lines().any(|l| l.trim() == "can-host-socketcand") {
            Ok(())
        } else {
            Err(format!(
                "{} is too old for vcan-rs: it has no can-host-socketcand; install a newer qemu-system-e200",
                qemu.display()
            ))
        }
    }

    pub fn qemu_object(name: &str) -> String {
        format!("can-host-socketcand,id=canhost0,if={name},canbus=canbus0")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn broker_status() {
            let list = parse(
                r#"{"version":1,"ok":true,"result":{"interfaces":[
                {"id":1,"name":"can0","state":"down"},{"id":3,"name":"vcan0","state":"active"}]}}"#,
            )
            .unwrap();
            assert!(usable(&list, "vcan0").is_ok());
            assert!(usable(&list, "can0").unwrap_err().contains("vcanctl start can0"));
            assert!(usable(&list, "vcan9").unwrap_err().contains("does not exist"));
            assert!(parse(r#"{"version":1,"ok":false,"error":"no"}"#).is_err());
        }
    }
}
