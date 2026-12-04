//! OpenVMM control and input client over `reims_input_hub` AF_UNIX socket (`vmmctl.sock`).
//!
//! Protocol: line-oriented UTF-8 commands:
//! - `ping` -> `ok pong`
//! - `status` -> `ok <summary>`
//! - `counts` -> `ok counts_written`
//! - `screenshot [display] <path>` -> `ok ...` (writes 24-bit BMP)
//! - `resize [display] <w> <h>` -> `ok ...`
//! - `hid <usage> <0|1>` -> `ok`
//! - `key <linux_code> <0|1>` -> `ok`
//! - `abs <x_0_32767> <y_0_32767> <buttons>` -> `ok`
//! - `wheel <dy>` -> `ok`
//! - `powerdown` / `reset` / `quit` -> `ok ...`

#![allow(dead_code)]

use crate::os::UnixStream;
use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::time::Duration;

pub struct VmmCtl {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    socket: std::path::PathBuf,
}

impl VmmCtl {
    pub fn connect(socket: &Path, timeout: Duration) -> Result<VmmCtl> {
        let s = UnixStream::connect(socket)
            .with_context(|| format!("connect to {}", socket.display()))?;
        let _ = s.set_read_timeout(Some(timeout));
        let _ = s.set_write_timeout(Some(timeout));
        let writer = s.try_clone().context("clone control socket")?;
        Ok(VmmCtl {
            reader: BufReader::new(s),
            writer,
            socket: socket.to_path_buf(),
        })
    }

    pub fn command(&mut self, line: &str) -> Result<String> {
        let clean = line.trim();
        self.writer
            .write_all(format!("{clean}\n").as_bytes())
            .with_context(|| format!("write `{clean}` to {}", self.socket.display()))?;
        self.writer
            .flush()
            .with_context(|| format!("flush `{clean}` to {}", self.socket.display()))?;
        let mut resp = String::new();
        let n = self
            .reader
            .read_line(&mut resp)
            .with_context(|| format!("read response from {}", self.socket.display()))?;
        if n == 0 {
            bail!("{} closed before replying to `{clean}`", self.socket.display());
        }
        let reply = resp.trim_end_matches(['\r', '\n']).to_string();
        if let Some(err) = reply.strip_prefix("err ") {
            bail!("{err}");
        }
        if !reply.starts_with("ok") {
            bail!("unexpected vmmctl reply to `{clean}`: {reply}");
        }
        Ok(reply)
    }

    pub fn ping(&mut self) -> Result<()> {
        let _ = self.command("ping")?;
        Ok(())
    }

    pub fn status(&mut self) -> Result<String> {
        self.command("status")
    }

    pub fn counts(&mut self) -> Result<()> {
        let _ = self.command("counts")?;
        Ok(())
    }

    pub fn powerdown(&mut self) -> Result<()> {
        let _ = self.command("powerdown")?;
        Ok(())
    }

    pub fn reset(&mut self) -> Result<()> {
        let _ = self.command("reset")?;
        Ok(())
    }

    pub fn quit(&mut self) -> Result<()> {
        let _ = self.command("quit")?;
        Ok(())
    }

    pub fn resize(&mut self, display: u32, w: u16, h: u16) -> Result<()> {
        let _ = self.command(&format!("resize {display} {w} {h}"))?;
        Ok(())
    }

    pub fn hid(&mut self, usage: u16, down: bool) -> Result<()> {
        let _ = self.command(&format!("hid {usage:#x} {}", u8::from(down)))?;
        Ok(())
    }

    pub fn key(&mut self, linux_code: u16, down: bool) -> Result<()> {
        let _ = self.command(&format!("key {linux_code} {}", u8::from(down)))?;
        Ok(())
    }

    pub fn abs(&mut self, x: u16, y: u16, buttons: u8) -> Result<()> {
        let _ = self.command(&format!("abs {} {} {buttons}", x.min(32767), y.min(32767)))?;
        Ok(())
    }

    pub fn wheel(&mut self, dy: i32) -> Result<()> {
        let _ = self.command(&format!("wheel {dy}"))?;
        Ok(())
    }

    /// Captures display `display` as BMP at `dest` and returns the BMP bytes.
    /// Since `reims_input_hub` splits commands by ASCII whitespace, paths containing whitespace
    /// are routed through a whitespace-free temp file first.
    pub fn screenshot(&mut self, display: u32, dest: &Path) -> Result<Vec<u8>> {
        let dest_str = dest.to_string_lossy();
        if dest_str.chars().any(char::is_whitespace) {
            let tmp = std::env::temp_dir().join(format!(
                "reims-shot-{}-{}.bmp",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            let tmp_str = tmp.to_string_lossy();
            if tmp_str.chars().any(char::is_whitespace) {
                bail!(
                    "cannot stage screenshot because TEMP path {} contains spaces",
                    tmp.display()
                );
            }
            let res = self.command(&format!("screenshot {display} {tmp_str}"));
            if let Err(e) = res {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            let bytes = std::fs::read(&tmp)
                .with_context(|| format!("read temp screenshot {}", tmp.display()))?;
            let _ = std::fs::remove_file(&tmp);
            std::fs::write(dest, &bytes)
                .with_context(|| format!("write screenshot {}", dest.display()))?;
            Ok(bytes)
        } else {
            let _ = self.command(&format!("screenshot {display} {dest_str}"))?;
            std::fs::read(dest).with_context(|| format!("read screenshot {}", dest.display()))
        }
    }

    /// Sends graceful macOS shutdown (`Ctrl-Opt-Cmd-Power` via USB HID + ACPI powerdown).
    pub fn graceful_shutdown(&mut self) -> Result<()> {
        // Send Ctrl+Opt+Cmd+Power HID sequence for macOS GUI login/desktop
        for m in [0xE0u16, 0xE2, 0xE3] {
            let _ = self.hid(m, true);
        }
        let _ = self.hid(0x66, true);
        let _ = self.key(116, true);
        std::thread::sleep(Duration::from_millis(80));
        let _ = self.key(116, false);
        let _ = self.hid(0x66, false);
        for m in [0xE3u16, 0xE2, 0xE0] {
            let _ = self.hid(m, false);
        }
        self.powerdown()
    }
}

pub fn run(socket: &Path, timeout: Duration, line: &str) -> Result<String> {
    VmmCtl::connect(socket, timeout)?.command(line)
}

/// Maps QEMU qcode strings (from `view/keys.rs`) to `(usb_hid_usage, linux_keycode)`.
pub fn qcode_to_codes(q: &str) -> Option<(u16, u16)> {
    Some(match q {
        "a" => (0x04, 30),
        "b" => (0x05, 48),
        "c" => (0x06, 46),
        "d" => (0x07, 32),
        "e" => (0x08, 18),
        "f" => (0x09, 33),
        "g" => (0x0A, 34),
        "h" => (0x0B, 35),
        "i" => (0x0C, 23),
        "j" => (0x0D, 36),
        "k" => (0x0E, 37),
        "l" => (0x0F, 38),
        "m" => (0x10, 50),
        "n" => (0x11, 49),
        "o" => (0x12, 24),
        "p" => (0x13, 25),
        "q" => (0x14, 16),
        "r" => (0x15, 19),
        "s" => (0x16, 31),
        "t" => (0x17, 20),
        "u" => (0x18, 22),
        "v" => (0x19, 47),
        "w" => (0x1A, 17),
        "x" => (0x1B, 45),
        "y" => (0x1C, 21),
        "z" => (0x1D, 44),
        "1" => (0x1E, 2),
        "2" => (0x1F, 3),
        "3" => (0x20, 4),
        "4" => (0x21, 5),
        "5" => (0x22, 6),
        "6" => (0x23, 7),
        "7" => (0x24, 8),
        "8" => (0x25, 9),
        "9" => (0x26, 10),
        "0" => (0x27, 11),
        "ret" => (0x28, 28),
        "esc" => (0x29, 1),
        "backspace" => (0x2A, 14),
        "tab" => (0x2B, 15),
        "spc" => (0x2C, 57),
        "minus" => (0x2D, 12),
        "equal" => (0x2E, 13),
        "bracket_left" => (0x2F, 26),
        "bracket_right" => (0x30, 27),
        "backslash" => (0x31, 43),
        "semicolon" => (0x33, 39),
        "apostrophe" => (0x34, 40),
        "grave_accent" => (0x35, 41),
        "comma" => (0x36, 51),
        "dot" => (0x37, 52),
        "slash" => (0x38, 53),
        "caps_lock" => (0x39, 58),
        "f1" => (0x3A, 59),
        "f2" => (0x3B, 60),
        "f3" => (0x3C, 61),
        "f4" => (0x3D, 62),
        "f5" => (0x3E, 63),
        "f6" => (0x3F, 64),
        "f7" => (0x40, 65),
        "f8" => (0x41, 66),
        "f9" => (0x42, 67),
        "f10" => (0x43, 68),
        "f11" => (0x44, 87),
        "f12" => (0x45, 88),
        "insert" => (0x49, 110),
        "home" => (0x4A, 102),
        "pgup" => (0x4B, 104),
        "delete" => (0x4C, 111),
        "end" => (0x4D, 107),
        "pgdn" => (0x4E, 109),
        "right" => (0x4F, 106),
        "left" => (0x50, 105),
        "down" => (0x51, 108),
        "up" => (0x52, 103),
        "ctrl" => (0xE0, 29),
        "shift" => (0xE1, 42),
        "alt" => (0xE2, 56),
        "meta_l" => (0xE3, 125),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os::UnixListener;

    #[test]
    fn vmmctl_executes_line_commands_over_unix_socket() {
        let dir = std::env::temp_dir().join(format!("reims-vmmctl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("vmmctl.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let rec = seen.clone();
        let srv = std::thread::spawn(move || {
            for conn in listener.incoming().map_while(Result::ok) {
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut writer = conn;
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let cmd = line.trim().to_string();
                    rec.lock().unwrap().push(cmd.clone());
                    if cmd == "counts" {
                        let _ = writer.write_all(b"err no display hook\n");
                    } else if cmd == "ping" {
                        let _ = writer.write_all(b"ok pong\n");
                    } else {
                        let _ = writer.write_all(b"ok\n");
                    }
                    let _ = writer.flush();
                    line.clear();
                }
            }
        });
        let mut c = VmmCtl::connect(&sock, Duration::from_secs(2)).unwrap();
        c.ping().unwrap();
        c.hid(0x04, true).unwrap();
        c.powerdown().unwrap();
        let err = c.counts().unwrap_err();
        assert!(err.to_string().contains("no display hook"), "{err:#}");
        drop(c);
        drop(srv);
        let got = seen.lock().unwrap().clone();
        assert_eq!(got, vec!["ping", "hid 0x4 1", "powerdown", "counts"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
