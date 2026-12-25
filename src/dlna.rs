//! DLNA/UPnP control point: SSDP discovery of a MediaRenderer and AVTransport control.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use anyhow::{anyhow, bail, Result};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

const AVT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const RC: &str = "urn:schemas-upnp-org:service:RenderingControl:1";

/// Text for an XML element. Characters XML doesn't allow are left out: one of them (from a
/// damaged tag, say) would make a renderer refuse the whole request.
fn esc(s: &str) -> String {
    let s: String = s.chars().filter(|c| crate::metabase::xml_char(*c)).collect();
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}
fn unesc(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}
/// Text of the first `<name>` element (any namespace prefix on the caller's side).
fn tag(xml: &str, name: &str) -> Option<String> {
    let open = xml.find(&format!("<{name}"))?;
    let start = open + xml[open..].find('>')? + 1;
    let end = start + xml[start..].find(&format!("</{name}>"))?;
    Some(unesc(xml[start..end].trim()))
}

/// Longest reply taken from a renderer: its SOAP answers and device description are far smaller.
const MAX_REPLY: u64 = 1 << 20;

fn http(addr: SocketAddr, request: &str) -> Result<(u16, String)> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.write_all(request.as_bytes())?;
    let mut raw = Vec::new();
    s.take(MAX_REPLY + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_REPLY {
        bail!("{addr} sent a reply of more than {MAX_REPLY} bytes");
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map(|x| x.1.to_string()).unwrap_or_default();
    Ok((status, body))
}

pub struct Renderer {
    /// Its UDN, which stays the same when it is renamed or gets another address.
    pub id: String,
    /// The name it gives itself.
    pub name: String,
    model: String,
    addr: SocketAddr,
    control: String,
    /// RenderingControl (volume, mute), when the renderer has it.
    rendering: Option<String>,
    /// This machine's address on the network that reaches the renderer.
    pub local_ip: IpAddr,
}

pub struct Position {
    pub uri: String,
    pub secs: f64,
}

fn hms(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}
fn parse_hms(s: &str) -> f64 {
    s.split(':').fold(0.0, |acc, p| acc * 60.0 + p.parse::<f64>().unwrap_or(0.0))
}

/// A renderer found on the network, as the settings remember it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// `Renderer::id`.
    pub id: String,
    /// `Renderer::name`. To show it, use `label`.
    pub name: String,
}

impl Device {
    /// The user's name for it, else its own.
    pub fn label(&self) -> String {
        crate::config::dlna_label(&self.id, &self.name)
    }
}

/// Find a renderer whose name or model contains `prefer` (falls back to the first one found).
pub fn discover(prefer: &str) -> Result<Renderer> {
    scan(Some(&|r| r.matches(prefer)))?.into_iter().next().ok_or_else(|| anyhow!("no DLNA renderer answered on the network"))
}

/// Find this renderer and no other.
pub fn find(d: &Device) -> Result<Renderer> {
    let is = |r: &Renderer| r.id == d.id;
    scan(Some(&is))?.into_iter().find(is).ok_or_else(|| anyhow!("{} did not answer: is it switched on and on this network?", d.label()))
}

/// Put what a search found into the settings: devices found before stay (one may only be
/// switched off), and the one named as the output keeps that place under the name it has now
/// (it may have been renamed, or named by its model) rather than being listed twice. Returns
/// how many are new.
pub fn merge(s: &mut crate::config::Settings, found: Vec<Renderer>) -> usize {
    let mut new = 0;
    let chosen = s.dlna_devices.iter().find(|d| d.name == s.dlna_renderer).map(|d| d.id.clone());
    let same = |r: &&Renderer| chosen.as_ref().map_or_else(|| r.matches(&s.dlna_renderer), |id| *id == r.id);
    if let Some(r) = found.iter().find(same).filter(|_| !s.dlna_renderer.is_empty()) {
        s.dlna_renderer = r.name.clone();
    }
    for r in found {
        let d = Device { id: r.id, name: r.name };
        match s.dlna_devices.iter_mut().find(|x| x.id == d.id) {
            Some(x) => *x = d,
            None => {
                s.dlna_devices.push(d);
                new += 1;
            }
        }
    }
    new
}

/// Every renderer that answers within a few seconds, for Settings here and in the app.
pub fn devices() -> Result<Vec<Renderer>> {
    let mut all: Vec<Renderer> = Vec::new();
    for r in scan(None)? {
        // One with two network connections answers on both.
        if !all.iter().any(|d| d.id == r.id) {
            all.push(r);
        }
    }
    Ok(all)
}

/// Renderers that answer an SSDP search. With `wanted`, stops at the first it accepts and
/// returns only that one.
fn scan(wanted: Option<&dyn Fn(&Renderer) -> bool>) -> Result<Vec<Renderer>> {
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    sock.set_read_timeout(Some(Duration::from_millis(400)))?;
    let search = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\n\
                  ST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
    let mut found: Vec<Renderer> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut last_send = None;
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        if last_send.is_none_or(|t: Instant| t.elapsed() > Duration::from_secs(1)) {
            sock.send_to(search.as_bytes(), "239.255.255.250:1900")?;
            last_send = Some(Instant::now());
        }
        let Ok((n, _)) = sock.recv_from(&mut buf) else { continue };
        let reply = String::from_utf8_lossy(&buf[..n]);
        let Some(location) = reply
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("location:"))
            .map(|l| l[9..].trim().to_string())
        else {
            continue;
        };
        if seen.contains(&location) {
            continue;
        }
        seen.push(location.clone());
        if let Ok(r) = describe(&location) {
            if wanted.is_some_and(|w| w(&r)) {
                return Ok(vec![r]);
            }
            found.push(r);
        }
    }
    Ok(found)
}

/// The path a control URL names on its device: some give the whole address. One without a slash in
/// front counts from the root.
fn local_path(url: &str) -> String {
    let path = match url.strip_prefix("http://") {
        Some(rest) => rest.split_once('/').map_or("", |(_, path)| path),
        None => url.trim_start_matches('/'),
    };
    format!("/{path}")
}

fn describe(location: &str) -> Result<Renderer> {
    let rest = location.strip_prefix("http://").ok_or_else(|| anyhow!("unsupported location"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let addr: SocketAddr = if host.contains(':') { host.parse()? } else { format!("{host}:80").parse()? };
    let (status, xml) = http(addr, &format!("GET /{path} HTTP/1.0\r\nHost: {host}\r\n\r\n"))?;
    if status != 200 {
        bail!("description fetch failed");
    }
    let service = xml
        .split("<service>")
        .find(|s| s.contains(AVT))
        .ok_or_else(|| anyhow!("renderer has no AVTransport service"))?;
    let control = local_path(&tag(service, "controlURL").ok_or_else(|| anyhow!("no control URL"))?);
    let rendering = xml.split("<service>").find(|s| s.contains(RC)).and_then(|s| tag(s, "controlURL")).map(|c| local_path(&c));
    let model = tag(&xml, "modelName").unwrap_or_default();
    let name = tag(&xml, "friendlyName").filter(|n| !n.is_empty()).unwrap_or_else(|| model.clone());
    let probe = UdpSocket::bind("0.0.0.0:0")?;
    probe.connect(addr)?;
    let id = tag(&xml, "UDN").filter(|u| !u.is_empty()).unwrap_or_else(|| name.clone());
    Ok(Renderer { id, name, model, addr, control, rendering, local_ip: probe.local_addr()?.ip() })
}

impl Renderer {
    /// The user's name for it, else its own.
    pub fn label(&self) -> String {
        crate::config::dlna_label(&self.id, &self.name)
    }

    /// Is `text` part of its name or model ("Name (Model)")?
    pub fn matches(&self, text: &str) -> bool {
        format!("{} ({})", self.name, self.model).to_lowercase().contains(&text.to_lowercase())
    }

    fn soap(&self, action: &str, args: &[(&str, String)]) -> Result<String> {
        self.soap_to(AVT, &self.control, action, args)
    }

    fn soap_to(&self, service: &str, control: &str, action: &str, args: &[(&str, String)]) -> Result<String> {
        let mut body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"{service}\">\
             <InstanceID>0</InstanceID>"
        );
        for (k, v) in args {
            body += &format!("<{k}>{}</{k}>", esc(v));
        }
        body += &format!("</u:{action}></s:Body></s:Envelope>");
        let req = format!(
            "POST {} HTTP/1.0\r\nHost: {}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\n\
             SOAPACTION: \"{service}#{action}\"\r\nContent-Length: {}\r\n\r\n{body}",
            control,
            self.addr,
            body.len()
        );
        let (status, reply) = http(self.addr, &req)?;
        if status != 200 {
            let why = tag(&reply, "errorDescription").or_else(|| tag(&reply, "errorCode")).unwrap_or_default();
            bail!("{} refused {action}: {status} {why}", self.name);
        }
        Ok(reply)
    }

    /// Load a track (or queue it as the gapless follow-on when `next`).
    pub fn set_uri(&self, next: bool, url: &str, mime: &str, features: &str, title: &str, artist: &str, album: &str, secs: f64) -> Result<()> {
        let meta = format!(
            "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
             xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\"><item id=\"0\" parentID=\"-1\" restricted=\"1\">\
             <dc:title>{}</dc:title><upnp:artist>{}</upnp:artist><dc:creator>{}</dc:creator><upnp:album>{}</upnp:album>\
             <upnp:class>object.item.audioItem.musicTrack</upnp:class>\
             <res protocolInfo=\"http-get:*:{mime}:{features}\" duration=\"{}.000\">{}</res></item></DIDL-Lite>",
            esc(title),
            esc(artist),
            esc(artist),
            esc(album),
            hms(secs),
            esc(url)
        );
        let (action, uri, md) = if next {
            ("SetNextAVTransportURI", "NextURI", "NextURIMetaData")
        } else {
            ("SetAVTransportURI", "CurrentURI", "CurrentURIMetaData")
        };
        self.soap(action, &[(uri, url.to_string()), (md, meta)]).map(|_| ())
    }

    pub fn play(&self) -> Result<()> {
        self.soap("Play", &[("Speed", "1".into())]).map(|_| ())
    }
    pub fn pause(&self) -> Result<()> {
        self.soap("Pause", &[]).map(|_| ())
    }
    pub fn stop(&self) -> Result<()> {
        self.soap("Stop", &[]).map(|_| ())
    }
    pub fn seek(&self, secs: f64) -> Result<()> {
        self.soap("Seek", &[("Unit", "REL_TIME".into()), ("Target", hms(secs))]).map(|_| ())
    }
    /// STOPPED, PLAYING, PAUSED_PLAYBACK, TRANSITIONING or NO_MEDIA_PRESENT.
    pub fn state(&self) -> Result<String> {
        let r = self.soap("GetTransportInfo", &[])?;
        Ok(tag(&r, "CurrentTransportState").unwrap_or_default())
    }
    fn rendering(&self, action: &str, args: &[(&str, String)]) -> Result<String> {
        let control = self.rendering.as_deref().ok_or_else(|| anyhow!("{} has no volume control", self.name))?;
        let mut all = vec![("Channel", "Master".to_string())];
        all.extend(args.iter().map(|(k, v)| (*k, v.clone())));
        self.soap_to(RC, control, action, &all)
    }

    /// The renderer's own volume, 0 to 100.
    pub fn volume(&self) -> Result<u32> {
        let r = self.rendering("GetVolume", &[])?;
        tag(&r, "CurrentVolume").and_then(|v| v.parse().ok()).ok_or_else(|| anyhow!("no volume in reply"))
    }
    pub fn set_volume(&self, level: u32) -> Result<()> {
        self.rendering("SetVolume", &[("DesiredVolume", level.min(100).to_string())]).map(|_| ())
    }
    pub fn muted(&self) -> Result<bool> {
        let r = self.rendering("GetMute", &[])?;
        Ok(tag(&r, "CurrentMute").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")))
    }
    pub fn set_mute(&self, on: bool) -> Result<()> {
        self.rendering("SetMute", &[("DesiredMute", if on { "1" } else { "0" }.to_string())]).map(|_| ())
    }

    pub fn position(&self) -> Result<Position> {
        let r = self.soap("GetPositionInfo", &[])?;
        Ok(Position { uri: tag(&r, "TrackURI").unwrap_or_default(), secs: parse_hms(&tag(&r, "RelTime").unwrap_or_default()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn control_characters_left_out() {
        assert_eq!(esc("T\x01wo\0 & <\u{FFFF}é>\t"), "Two &amp; &lt;é&gt;\t");
    }

    #[test]
    fn replies_over_the_limit_are_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let head = b"HTTP/1.0 200 OK\r\n\r\n";
        // A renderer on 127.0.0.1 whose replies are this many bytes in all.
        let sizes = [head.len() + 100, MAX_REPLY as usize, 4 << 20];
        std::thread::spawn(move || {
            for size in sizes {
                let (mut c, _) = listener.accept().unwrap();
                let (mut request, mut buf) = (Vec::new(), [0u8; 1024]);
                while !request.ends_with(b"\r\n\r\n") {
                    match c.read(&mut buf) {
                        Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let mut reply = head.to_vec();
                reply.resize(size, b'x');
                let _ = c.write_all(&reply);
            }
        });
        let get = || http(addr, "GET / HTTP/1.0\r\n\r\n");
        let (status, body) = get().unwrap();
        assert_eq!((status, body.len()), (200, 100));
        let (status, body) = get().unwrap();
        assert_eq!((status, body.len()), (200, MAX_REPLY as usize - head.len()));
        assert!(get().is_err());
    }
}
