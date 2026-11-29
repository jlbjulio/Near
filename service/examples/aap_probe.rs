//! Hardware check for the service: opens the AAP channel through \\.\pipe\Near.Aap, runs the app's init sequence and
//! sets a listening mode, printing every packet the AirPods send for 8 s.
//! Usage: aap_probe <AABBCCDDEEFF> [off|anc|transparency|adaptive]
use std::{
    fs::OpenOptions,
    io::{Read, Write},
    sync::mpsc,
    time::Duration,
};

const HANDSHAKE: [u8; 16] = [0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x02, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
const FEATURE_FLAGS: [u8; 14] = [0x04, 0x00, 0x04, 0x00, 0x4D, 0x00, 0xFF, 0x00, 0, 0, 0, 0, 0, 0];
const NOTIFICATIONS: [u8; 10] = [0x04, 0x00, 0x04, 0x00, 0x0F, 0x00, 0xFF, 0xFF, 0xFF, 0xFF];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(address) = args.first().and_then(|a| u64::from_str_radix(&a.replace(':', ""), 16).ok()) else {
        eprintln!("usage: aap_probe <AABBCCDDEEFF> [off|anc|transparency|adaptive]");
        std::process::exit(2);
    };
    let mode = match args.get(1).map(String::as_str) {
        None => None,
        Some("off") => Some(1u8),
        Some("anc") => Some(2),
        Some("transparency") => Some(3),
        Some("adaptive") => Some(4),
        Some(other) => {
            eprintln!("unknown mode {other}");
            std::process::exit(2);
        }
    };
    let mut pipe = OpenOptions::new().read(true).write(true).open(r"\\.\pipe\Near.Aap").unwrap_or_else(|e| {
        eprintln!("service pipe not available: {e}");
        std::process::exit(1);
    });
    let mut hello = b"AP".to_vec();
    hello.extend_from_slice(&address.to_le_bytes());
    pipe.write_all(&hello).unwrap();
    let mut buf = vec![0u8; 4096];
    let n = pipe.read(&mut buf).unwrap();
    let error = if n >= 5 && buf[0] == 0x02 { u32::from_le_bytes(buf[1..5].try_into().unwrap()) } else { u32::MAX };
    println!("open: {error}");
    if error != 0 {
        std::process::exit(1);
    }
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let mut reader = pipe.try_clone().unwrap();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let show = |m: &[u8]| println!("<- {:02X?}", m);
    pipe.write_all(&HANDSHAKE).unwrap();
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(m) => show(&m),
        Err(_) => {
            eprintln!("no reply to the handshake within 10 s");
            std::process::exit(1);
        }
    }
    std::thread::sleep(Duration::from_millis(100));
    pipe.write_all(&FEATURE_FLAGS).unwrap();
    pipe.write_all(&NOTIFICATIONS).unwrap();
    if let Some(mode) = mode {
        pipe.write_all(&[0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, mode, 0x00, 0x00, 0x00]).unwrap();
        println!("-> listening mode {mode}");
    }
    let end = std::time::Instant::now() + Duration::from_secs(8);
    while let Some(left) = end.checked_duration_since(std::time::Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(m) => show(&m),
            Err(_) => break,
        }
    }
}
