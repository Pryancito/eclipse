//! Drivers launched from manifests: one file per driver, one service per
//! device.
//!
//! A driver that runs as a process used to be a numbered service file per
//! device it might find (`uhda`, `uhda2`, ... `uhda4`), each with a wrapper
//! that looked its number up in `/proc/udrivers`. A machine with one device
//! more than files had no driver for it, and a root that missed a file
//! (an upgrade from an older medium) left a device it had silent.
//!
//! Now a driver says once, in `/etc/eclipse/drivers/NAME.driver`, which
//! devices it takes, and init makes a service for every device of this
//! boot that matches, named after where the device sits:
//!
//! ```text
//! # The userspace driver of Intel HD Audio controllers.
//! exec  = /bin/udrv-hda {index}
//! match = kind hda
//! match = pci class=0403
//! ```
//!
//! on a machine whose `/proc/udevices` says
//!
//! ```text
//! hda@0  pci:0000:00:1f.3  id=8086:a348 class=040300
//! hda@1  pci:0000:01:00.1  id=10de:10f9 class=040300
//! ```
//!
//! is the services `hda-00:1f.3` (`exec = /bin/udrv-hda 0`,
//! `udriver = hda@0`) and `hda-01:00.1`, supervised as any other: the same
//! restarts, the same state file, the same control requests.
//!
//! `match` is `kind K` (a device of that kind, the word the kernel lists it
//! by) or `pci` with `id=VVVV:DDDD`, `id=VVVV:*` and `class=` (two, four or
//! six hex digits: class, subclass, programming interface). A device goes
//! to one driver only: the one whose rule says most of it (a whole PCI
//! identity, then a vendor, then a class, then a kind), the first by name
//! between equals. `exec` and `log` take `{index}` (the `N` of `hda@N`),
//! `{kind}` (`hda`), `{device}` (`hda@1`), `{place}` (`pci:0000:01:00.1`) and `{name}` (the
//! service's). Every other key is a service file's (`after`, `log`,
//! `oom_score_adj`, `wait_path`...), the same for every device.
//!
//! A numbered service file left by an older image that drives a kind a
//! manifest now takes is not started ([`retired`]): two drivers would race
//! for the same device.

use std::fs;
use std::path::Path;

/// Where the manifests are.
pub(crate) const DRIVERS_DIR: &str = "/etc/eclipse/drivers";

/// What a manifest matches a device by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Rule {
    /// The kind the kernel lists it by (`hda`).
    Kind(String),
    /// A PCI function: its vendor, its device, its class code under a mask.
    Pci {
        vendor: Option<u16>,
        device: Option<u16>,
        /// `(value, mask)` over `class << 16 | subclass << 8 | prog_if`.
        class: Option<(u32, u32)>,
    },
}

impl Rule {
    /// How much of a device it names: a device goes to the rule that says
    /// most. 0 when it does not match.
    fn score(&self, dev: &Device) -> u32 {
        match self {
            Rule::Kind(kind) => u32::from(*kind == dev.kind),
            Rule::Pci {
                vendor,
                device,
                class,
            } => {
                let (Some(id), Some(code)) = (dev.id, dev.class) else {
                    return 0;
                };
                let mut score = 1;
                if let Some(v) = vendor {
                    if *v as u32 != id >> 16 {
                        return 0;
                    }
                    score += 4;
                }
                if let Some(d) = device {
                    if *d as u32 != id & 0xffff {
                        return 0;
                    }
                    score += 8;
                }
                if let Some((value, mask)) = class {
                    if code & mask != *value {
                        return 0;
                    }
                    score += 2;
                }
                score
            }
        }
    }
}

/// One driver's manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Manifest {
    /// The file's stem: `hda` for `hda.driver`.
    pub name: String,
    pub exec: String,
    pub rules: Vec<Rule>,
    /// The other `key = value` lines, handed to every instance's service.
    pub keys: Vec<(String, String)>,
    /// `instances = one`: one process for every device it takes (the
    /// i8042's keyboard and mouse, every NVIDIA GPU), a service named as
    /// the manifest.
    pub one: bool,
}

/// One device left to userspace, as `/proc/udevices` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Device {
    /// `hda@1`.
    pub name: String,
    pub kind: String,
    pub index: String,
    /// `pci:0000:01:00.1`, `mmio:0xfd580000`, `ports:0x60`, or `-`.
    pub place: String,
    pub id: Option<u32>,
    pub class: Option<u32>,
}

/// The keys of a service file a manifest may pass on.
const PASSED_ON: [&str; 8] = [
    "after",
    "requires",
    "log",
    "oom_score_adj",
    "wait_path",
    "wait_socket",
    "desktop",
    "cmdline",
];

/// `NAME.driver`'s text, or `None` (said why) when it cannot drive
/// anything: no `exec`, or no rule.
pub(crate) fn parse_manifest(
    name: &str,
    text: &str,
    warn: &mut dyn FnMut(String),
) -> Option<Manifest> {
    let mut exec = None;
    let mut rules = Vec::new();
    let mut keys = Vec::new();
    let mut one = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) else {
            continue;
        };
        match key {
            "exec" => exec = Some(value.to_string()),
            "match" => match parse_rule(value) {
                Some(rule) => rules.push(rule),
                None => warn(format!(
                    "warning: driver {name}: 'match = {value}' is not a rule; ignored"
                )),
            },
            "instances" => match value {
                "one" => one = true,
                "per-device" => one = false,
                other => warn(format!(
                    "warning: driver {name}: 'instances = {other}' is not one or per-device; one per device"
                )),
            },
            key if PASSED_ON.contains(&key) => keys.push((key.to_string(), value.to_string())),
            other => warn(format!(
                "warning: driver {name}: unknown key '{other}', ignored"
            )),
        }
    }
    let Some(exec) = exec.filter(|e| !e.is_empty()) else {
        warn(format!("warning: driver {name} has no 'exec', skipped"));
        return None;
    };
    if rules.is_empty() {
        warn(format!("warning: driver {name} has no 'match', skipped"));
        return None;
    }
    Some(Manifest {
        name: name.to_string(),
        exec,
        rules,
        keys,
        one,
    })
}

/// `kind hda`, `pci class=0403 id=10de:*`.
fn parse_rule(value: &str) -> Option<Rule> {
    let mut words = value.split_whitespace();
    match words.next()? {
        "kind" => {
            let kind = words.next()?;
            words.next().is_none().then(|| Rule::Kind(kind.to_string()))
        }
        "pci" => {
            let (mut vendor, mut device, mut class) = (None, None, None);
            for word in words {
                let (key, v) = word.split_once('=')?;
                match key {
                    "id" => {
                        let (ven, dev) = v.split_once(':')?;
                        vendor = Some(hex16(ven)?);
                        if dev != "*" {
                            device = Some(hex16(dev)?);
                        }
                    }
                    "class" => {
                        let bits = match v.len() {
                            2 => 8,
                            4 => 16,
                            6 => 24,
                            _ => return None,
                        };
                        let n = u32::from_str_radix(v, 16).ok()?;
                        let mask = ((1u32 << bits) - 1) << (24 - bits);
                        class = Some((n << (24 - bits), mask));
                    }
                    _ => return None,
                }
            }
            (vendor.is_some() || class.is_some()).then_some(Rule::Pci {
                vendor,
                device,
                class,
            })
        }
        _ => None,
    }
}

fn hex16(s: &str) -> Option<u16> {
    (s.len() == 4).then(|| u16::from_str_radix(s, 16).ok())?
}

/// `/proc/udevices`' lines. A line of `/proc/udrivers` (an older kernel's
/// only list) is a device with no place: kind rules still match it.
pub(crate) fn parse_devices(text: &str) -> Vec<Device> {
    text.lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let name = cols.next()?.trim();
            let (kind, index) = name.split_once('@')?;
            if kind.is_empty() || index.is_empty() {
                return None;
            }
            let place = cols
                .next()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .unwrap_or("-");
            let (mut id, mut class) = (None, None);
            for word in cols.next().unwrap_or("").split_whitespace() {
                match word.split_once('=') {
                    Some(("id", v)) => {
                        id = v.split_once(':').and_then(|(ven, dev)| {
                            Some((hex16(ven)? as u32) << 16 | hex16(dev)? as u32)
                        })
                    }
                    Some(("class", v)) => class = u32::from_str_radix(v, 16).ok(),
                    _ => {}
                }
            }
            Some(Device {
                name: name.to_string(),
                kind: kind.to_string(),
                index: index.to_string(),
                place: place.to_string(),
                id,
                class,
            })
        })
        .collect()
}

/// The service name of `manifest`'s driver of `dev`: its name and where the
/// device sits, in the letters init's control requests take
/// (`hda-01:00.1`, `genet-fd580000`, `ps2-60`), or its number when the
/// kernel did not say where (`hda-1`).
pub(crate) fn instance_name(manifest: &str, dev: &Device) -> String {
    let at = match dev.place.split_once(':') {
        // `pci:0000:01:00.1`: the domain is always 0 here.
        Some(("pci", bdf)) => bdf.strip_prefix("0000:").unwrap_or(bdf).to_string(),
        Some((_, addr)) => addr.trim_start_matches("0x").to_string(),
        None => dev.index.clone(),
    };
    let at: String = at
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "_-.:".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("{manifest}-{at}")
}

/// Each device with the manifest that takes it, by the rules above. A
/// device no manifest matches is left out.
pub(crate) fn assign<'a>(
    manifests: &'a [Manifest],
    devices: &'a [Device],
) -> Vec<(&'a Manifest, &'a Device)> {
    devices
        .iter()
        .filter_map(|dev| {
            let mut best: Option<(u32, &Manifest)> = None;
            for m in manifests {
                let score = m.rules.iter().map(|r| r.score(dev)).max().unwrap_or(0);
                if score > 0 && best.is_none_or(|(b, _)| score > b) {
                    best = Some((score, m));
                }
            }
            best.map(|(_, m)| (m, dev))
        })
        .collect()
}

/// The service file's text for `dev`'s instance of `m`.
pub(crate) fn service_text(m: &Manifest, dev: &Device, name: &str) -> String {
    let fill = |s: &str| {
        s.replace("{index}", &dev.index)
            .replace("{kind}", &dev.kind)
            .replace("{device}", &dev.name)
            .replace("{place}", &dev.place)
            .replace("{name}", name)
    };
    let mut text = format!(
        "exec = {}\ntype = respawn\nudriver = {}\n",
        fill(&m.exec),
        dev.name
    );
    for (key, value) in &m.keys {
        text.push_str(&format!("{key} = {}\n", fill(value)));
    }
    text
}

/// The services the manifests make of `devices`: name, service file text,
/// and the line the boot log says of it. Per device, named after where it
/// sits; a manifest of `instances = one` makes one, named as itself,
/// driving the first of its devices as the kernel lists them (its program
/// finds the others).
pub(crate) fn services(
    manifests: &[Manifest],
    devices: &[Device],
) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    let mut done_one: Vec<&str> = Vec::new();
    let assigned = assign(manifests, devices);
    for (m, dev) in &assigned {
        if m.one {
            if done_one.contains(&m.name.as_str()) {
                continue;
            }
            done_one.push(&m.name);
            let all: Vec<&str> = assigned
                .iter()
                .filter(|(o, _)| o.name == m.name)
                .map(|(_, d)| d.name.as_str())
                .collect();
            let said = format!("{}: drives {}", m.name, all.join(" "));
            out.push((
                m.name.clone(),
                service_text(m, dev, &m.name),
                said,
                m.name.clone(),
            ));
        } else {
            let name = instance_name(&m.name, dev);
            let said = format!("{name}: {} drives {} ({})", m.name, dev.name, dev.place);
            let text = service_text(m, dev, &name);
            out.push((name, text, said, m.name.clone()));
        }
    }
    out
}

/// What a change of the devices does to the services the manifests made:
/// `current` is each such service's name, file text and what the log said
/// of it, `wanted` what [`services`] makes of the devices now. A service
/// whose device went is stopped and dropped (`gone`); one for a device that
/// came is made and started (`new`); one whose text or devices are not what
/// they were (an `instances = one` service that has a device more or less)
/// is started again with the new text (`changed`), since its program finds
/// its devices when it starts. The rest is left running.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Changes {
    pub gone: Vec<String>,
    pub new: Vec<(String, String, String)>,
    pub changed: Vec<(String, String, String)>,
}

pub(crate) fn changes(
    current: &[(String, String, String)],
    wanted: &[(String, String, String, String)],
) -> Changes {
    let mut out = Changes::default();
    for (name, ..) in current {
        if !wanted.iter().any(|(n, ..)| n == name) {
            out.gone.push(name.clone());
        }
    }
    for (name, text, said, _) in wanted {
        match current.iter().find(|(n, ..)| n == name) {
            None => out.new.push((name.clone(), text.clone(), said.clone())),
            Some((_, was, was_said)) if was != text || was_said != said => {
                out.changed.push((name.clone(), text.clone(), said.clone()))
            }
            Some(_) => {}
        }
    }
    out
}

/// `after =` names a manifest to mean every service it made: `fs-mounts`
/// waits for `nvme` and gets `nvme-03:00.0` and `nvme-04:00.0`. `made` is
/// each manifest's name with the names of its services.
pub(crate) fn expand_after(after: &[String], made: &[(String, Vec<String>)]) -> Vec<String> {
    let mut out = Vec::new();
    for name in after {
        match made.iter().find(|(m, _)| m == name) {
            Some((_, names)) => out.extend(names.iter().cloned()),
            None => out.push(name.clone()),
        }
    }
    out
}

/// Every manifest in `dir`, by name (`read_dir` gives no order, and the
/// first by name wins a tie).
pub(crate) fn load(dir: &Path, warn: &mut dyn FnMut(String)) -> Vec<Manifest> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Manifest> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|x| x.to_str()) != Some("driver") {
                return None;
            }
            let name = path.file_stem()?.to_str()?.to_string();
            let text = fs::read_to_string(&path).ok()?;
            parse_manifest(&name, &text, warn)
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Whether a service file's `udriver =` value is a device of a kind some
/// manifest takes by kind: every alternative of it (`a|b`), so that a
/// service that drives something else besides keeps running.
pub(crate) fn retired(udriver: &str, manifests: &[Manifest]) -> bool {
    udriver.split('|').all(|alt| {
        let kind = alt.split(['@', '/']).next().unwrap_or(alt);
        manifests.iter().any(|m| {
            m.rules
                .iter()
                .any(|r| matches!(r, Rule::Kind(k) if k == kind))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_that_comes_gets_its_driver_and_one_that_goes_loses_it() {
        let hda = manifest("hda", "exec = /bin/udrv-hda {index}\nmatch = kind hda\n");
        let net = manifest(
            "e1000e",
            "exec = /usr/local/bin/eclipse-unet e1000e {index}\ninstances = one\nmatch = kind e1000e\n",
        );
        let ms = [net, hda];
        let before = parse_devices(
            "hda@0\tpci:0000:00:1f.3\tid=8086:a348 class=040300\n\
             e1000e@0\tpci:0000:00:02.0\tid=8086:10d3 class=020000\n\
             e1000e@1\tpci:0000:00:03.0\tid=8086:10d3 class=020000\n",
        );
        let current: Vec<(String, String, String)> = services(&ms, &before)
            .into_iter()
            .map(|(n, t, said, _)| (n, t, said))
            .collect();
        assert_eq!(
            changes(&current, &services(&ms, &before)),
            Changes::default(),
            "nothing changed, nothing to do"
        );
        // A second HD Audio controller comes, and the first e1000e goes.
        let after = parse_devices(
            "hda@0\tpci:0000:00:1f.3\tid=8086:a348 class=040300\n\
             e1000e@1\tpci:0000:00:03.0\tid=8086:10d3 class=020000\n\
             hda@1\tpci:0000:05:00.0\tid=8086:2668 class=040300\n",
        );
        let c = changes(&current, &services(&ms, &after));
        assert!(c.gone.is_empty(), "{c:?}");
        assert_eq!(
            c.new.iter().map(|(n, ..)| n.as_str()).collect::<Vec<_>>(),
            ["hda-05:00.0"]
        );
        assert!(
            c.new[0].1.contains("exec = /bin/udrv-hda 1\n"),
            "{}",
            c.new[0].1
        );
        // The e1000e's one process starts again on the card that is left.
        assert_eq!(c.changed.len(), 1, "{c:?}");
        assert_eq!(c.changed[0].0, "e1000e");
        assert!(c.changed[0].1.contains("eclipse-unet e1000e 1\n"));
        // A card more is a start again too: the process takes its cards
        // when it starts.
        let more = parse_devices(
            "hda@0\tpci:0000:00:1f.3\tid=8086:a348 class=040300\n\
             e1000e@0\tpci:0000:00:02.0\tid=8086:10d3 class=020000\n\
             e1000e@1\tpci:0000:00:03.0\tid=8086:10d3 class=020000\n\
             e1000e@2\tpci:0000:06:00.0\tid=8086:10d3 class=020000\n",
        );
        let c = changes(&current, &services(&ms, &more));
        assert_eq!(
            c.changed
                .iter()
                .map(|(n, ..)| n.as_str())
                .collect::<Vec<_>>(),
            ["e1000e"]
        );
        assert!(c.new.is_empty() && c.gone.is_empty());
        // And every e1000e goes: its service goes with them.
        let none = parse_devices("hda@0\tpci:0000:00:1f.3\tid=8086:a348 class=040300\n");
        let c = changes(&current, &services(&ms, &none));
        assert_eq!(c.gone, ["e1000e"]);
    }

    fn manifest(name: &str, text: &str) -> Manifest {
        parse_manifest(name, text, &mut |w| panic!("{w}")).unwrap()
    }

    const UDEVICES: &str = "hda@0\tpci:0000:00:1f.3\tid=8086:a348 class=040300\n\
                            hda@1\tpci:0000:01:00.1\tid=10de:10f9 class=040300\n\
                            genet@0\tmmio:0xfd580000\n\
                            i8042@0\tports:0x60\n\
                            kernel-net@0\t-\n";

    #[test]
    fn the_kernels_list_is_read_with_or_without_places() {
        let devs = parse_devices(UDEVICES);
        assert_eq!(devs.len(), 5);
        assert_eq!(devs[1].kind, "hda");
        assert_eq!(devs[1].index, "1");
        assert_eq!(devs[1].place, "pci:0000:01:00.1");
        assert_eq!(devs[1].id, Some(0x10de_10f9));
        assert_eq!(devs[1].class, Some(0x04_03_00));
        assert_eq!(devs[2].place, "mmio:0xfd580000");
        assert_eq!(devs[2].id, None);
        // An older kernel's `/proc/udrivers`.
        let old = parse_devices("virtio-blk@1\nhda@0\n");
        assert_eq!(old[1].name, "hda@0");
        assert_eq!(old[1].place, "-");
    }

    #[test]
    fn every_device_gets_a_service_named_after_where_it_sits() {
        let hda = manifest(
            "hda",
            "# HD Audio\nexec = /bin/udrv-hda {index}\nmatch = kind hda\nlog = /tmp/{name}.log\n",
        );
        let devs = parse_devices(UDEVICES);
        let got: Vec<_> = assign(std::slice::from_ref(&hda), &devs)
            .into_iter()
            .map(|(m, d)| {
                let name = instance_name(&m.name, d);
                let text = service_text(m, d, &name);
                (name, text)
            })
            .collect();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, "hda-00:1f.3");
        assert_eq!(
            got[1],
            (
                "hda-01:00.1".to_string(),
                "exec = /bin/udrv-hda 1\ntype = respawn\nudriver = hda@1\nlog = /tmp/hda-01:00.1.log\n"
                    .to_string()
            )
        );
        let at = |line| instance_name("x", &parse_devices(line)[0]);
        assert_eq!(at("genet@0\tmmio:0xfd580000"), "x-fd580000");
        assert_eq!(at("i8042@0\tports:0x60"), "x-60");
        assert_eq!(at("hda@3"), "x-3");
    }

    #[test]
    fn the_rule_that_says_most_of_a_device_takes_it() {
        let by_kind = manifest("a-kind", "exec = /bin/k\nmatch = kind hda\n");
        let by_class = manifest("b-class", "exec = /bin/c\nmatch = pci class=0403\n");
        let by_vendor = manifest("c-vendor", "exec = /bin/v\nmatch = pci id=10de:*\n");
        let by_id = manifest("d-id", "exec = /bin/i\nmatch = pci id=10de:10f9\n");
        let devs = parse_devices(UDEVICES);
        let who = |ms: &[Manifest], i: usize| {
            assign(ms, &devs)
                .into_iter()
                .find(|(_, d)| d.name == devs[i].name)
                .map(|(m, _)| m.name.clone())
        };
        let all = [
            by_kind.clone(),
            by_class.clone(),
            by_vendor.clone(),
            by_id.clone(),
        ];
        assert_eq!(who(&all, 1).as_deref(), Some("d-id"));
        assert_eq!(who(&all, 0).as_deref(), Some("b-class"));
        assert_eq!(
            who(&[by_kind.clone(), by_vendor], 1).as_deref(),
            Some("c-vendor")
        );
        assert_eq!(who(&[by_kind], 0).as_deref(), Some("a-kind"));
        // Not PCI, no kind rule for it: nobody's.
        assert_eq!(who(&all, 2), None);
    }

    #[test]
    fn a_class_matches_by_as_many_digits_as_it_has() {
        let dev = |class: u32| Device {
            name: "pci-1234-5678@0".into(),
            kind: "pci".into(),
            index: "0".into(),
            place: "pci:0000:02:00.0".into(),
            id: Some(0x1234_5678),
            class: Some(class),
        };
        let rule = |s| parse_rule(s).unwrap();
        assert!(rule("pci class=04").score(&dev(0x04_01_00)) > 0);
        assert!(rule("pci class=0403").score(&dev(0x04_01_00)) == 0);
        assert!(rule("pci class=010802").score(&dev(0x01_08_02)) > 0);
        assert!(rule("pci class=010802").score(&dev(0x01_08_01)) == 0);
        assert!(rule("pci id=1234:5678 class=01").score(&dev(0x04_00_00)) == 0);
        for bad in [
            "pci",
            "pci class=4",
            "pci id=12:5678",
            "kind",
            "kind a b",
            "usb id=1",
        ] {
            assert_eq!(parse_rule(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_manifest_without_exec_or_rule_drives_nothing_and_says_so() {
        let mut said = Vec::new();
        assert!(parse_manifest("x", "match = kind hda\n", &mut |w| said.push(w)).is_none());
        assert!(parse_manifest("y", "exec = /bin/y\n", &mut |w| said.push(w)).is_none());
        assert!(parse_manifest(
            "z",
            "exec = /bin/z\nmatch = kind z\nexec_ = 1\n",
            &mut |w| said.push(w)
        )
        .is_some());
        assert_eq!(said.len(), 3, "{said:?}");
    }

    #[test]
    fn a_manifest_of_one_instance_makes_one_service_for_all_its_devices() {
        let ps2 = manifest(
            "ps2",
            "exec = /bin/udrv-ps2\ninstances = one\nmatch = kind i8042\nmatch = kind i8042-aux\n",
        );
        let hda = manifest("hda", "exec = /bin/udrv-hda {index}\nmatch = kind hda\n");
        let devs = parse_devices(
            "i8042@0\tports:0x60\ni8042-aux@0\tports:0x60\nhda@0\tpci:0000:00:04.0\n",
        );
        let got = services(&[hda, ps2], &devs);
        let names: Vec<_> = got.iter().map(|(n, _, _, _)| n.as_str()).collect();
        assert_eq!(names, ["ps2", "hda-00:04.0"]);
        assert_eq!(
            got[0].1,
            "exec = /bin/udrv-ps2\ntype = respawn\nudriver = i8042@0\n"
        );
        assert_eq!(got[0].2, "ps2: drives i8042@0 i8042-aux@0");
    }

    #[test]
    fn after_a_manifest_is_after_every_service_it_made() {
        let made = vec![
            (
                "nvme".to_string(),
                vec!["nvme-03:00.0".to_string(), "nvme-04:00.0".to_string()],
            ),
            ("ahci".to_string(), vec![]),
        ];
        let after: Vec<String> = ["nvme", "ahci", "mountd"].map(String::from).to_vec();
        assert_eq!(
            expand_after(&after, &made),
            ["nvme-03:00.0", "nvme-04:00.0", "mountd"]
        );
    }

    #[test]
    fn an_old_numbered_service_of_a_kind_a_manifest_takes_is_retired() {
        let hda = manifest("hda", "exec = /bin/udrv-hda {index}\nmatch = kind hda\n");
        let ms = [hda];
        assert!(retired("hda/2", &ms));
        assert!(retired("hda", &ms));
        assert!(retired("hda@0", &ms));
        assert!(!retired("xhci/2", &ms));
        // Drives something no manifest takes too: it stays.
        assert!(!retired("hda|xhci", &ms));
    }
}
