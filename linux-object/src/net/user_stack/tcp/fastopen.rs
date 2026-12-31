//! TCP Fast Open of a socket the stack carries (RFC 7413), as Linux has
//! it: what `sendto(MSG_FASTOPEN)` and `TCP_FASTOPEN_CONNECT` do
//! (`tcp_sendmsg_fastopen`, `tcp_fastopen_defer_connect`), and the cache
//! of the cookies servers gave (`tcp_fastopen_cache_get` and `_set`, in
//! Linux's TCP metrics), which says what a SYN carries.
//!
//! The stack's TCP sends the SYN as it is told ([`fastopen_message`]),
//! and says what each SYN-ACK said ([`EV_FASTOPEN`]); the cache is here,
//! so that the system call knows at once how much of what it was given
//! went in the SYN, which is what it answers.

use super::*;

/// `TFO_CLIENT_ENABLE`.
pub(super) const CLIENT_ENABLE: i64 = 1;
/// `TFO_CLIENT_NO_COOKIE`.
const CLIENT_NO_COOKIE: i64 = 4;
/// `MAX_TCP_OPTION_SPACE`: what a SYN with data keeps for options, so
/// that a middlebox that adds some does not make it too long.
const OPTION_SPACE: usize = 40;
/// `TCP_FASTOPEN_KEY_LENGTH` and `TCP_FASTOPEN_KEY_BUF_LENGTH`.
pub(super) const KEY_LEN: usize = 16;
/// The socket options of Fast Open.
pub(super) const TCP_FASTOPEN: usize = 23;
pub(super) const TCP_FASTOPEN_CONNECT: usize = 30;
pub(super) const TCP_FASTOPEN_KEY: usize = 33;
pub(super) const TCP_FASTOPEN_NO_COOKIE: usize = 34;

/// What is kept of a server (`tcp_fastopen_metrics`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Kept {
    /// The MSS its SYN-ACK said, as low as ours.
    mss: u16,
    /// Its cookie, and whether it said it in the old option.
    cookie: Vec<u8>,
    exp: bool,
    try_exp: u8,
    syn_loss: u32,
}

/// The servers' cookies, oldest first.
static CACHE: Mutex<Vec<(IpAddress, Kept)>> = Mutex::new(Vec::new());

/// The most servers kept: `net.ipv4.tcp_fastopen_cookies`. Writing it
/// forgets every cookie, as `ip tcp_metrics flush` does.
fn most() -> usize {
    crate::net::sysctl::int("ipv4", "tcp_fastopen_cookies").unwrap_or(1024) as usize
}

/// `tcp_fastopen_cookies` was written: every cookie is forgotten.
pub fn forget_all() {
    CACHE.lock().clear();
}

/// What is kept of each server, oldest first: its address, the MSS its
/// SYN-ACK said and its cookie (`tcp_metrics_fill_info`).
pub fn kept() -> Vec<(IpAddress, u16, Vec<u8>)> {
    let cache = CACHE.lock();
    cache
        .iter()
        .map(|(at, k)| (*at, k.mss, k.cookie.clone()))
        .collect()
}

/// Forget what is kept of `server`: whether there was anything
/// (`tcp_metrics_nl_cmd_del` of an address).
pub fn forget(server: IpAddress) -> bool {
    let mut cache = CACHE.lock();
    let before = cache.len();
    cache.retain(|(at, _)| *at != server);
    cache.len() != before
}

/// `net.ipv4.tcp_fastopen` now.
pub(super) fn flags() -> i64 {
    crate::net::sysctl::int("ipv4", "tcp_fastopen").unwrap_or(CLIENT_ENABLE)
}

/// `tcp_fastopen_cache_get`: the MSS, the cookie and the option of
/// `server` (none known: a request, in the old option when that is what
/// is being tried).
fn cache_get(server: IpAddress) -> (Option<u16>, Vec<u8>, bool) {
    let cache = CACHE.lock();
    match cache.iter().find(|(at, _)| *at == server) {
        Some((_, kept)) => {
            let exp = if kept.cookie.is_empty() {
                kept.try_exp == 1 || kept.exp
            } else {
                kept.exp
            };
            (
                (kept.mss != 0).then_some(kept.mss),
                kept.cookie.clone(),
                exp,
            )
        }
        None => (None, Vec::new(), false),
    }
}

/// `tcp_fastopen_cache_set`: what a SYN-ACK of `server` said.
fn cache_set(
    server: IpAddress,
    mss: u16,
    cookie: Option<(Vec<u8>, bool)>,
    lost: bool,
    try_exp: u8,
) {
    let most = most();
    if most == 0 {
        return;
    }
    let mut cache = CACHE.lock();
    let at = match cache.iter().position(|(s, _)| *s == server) {
        Some(at) => at,
        None => {
            if cache.len() >= most {
                cache.remove(0);
            }
            cache.push((server, Kept::default()));
            cache.len() - 1
        }
    };
    let kept = &mut cache[at].1;
    if mss != 0 {
        kept.mss = mss;
    }
    match cookie {
        Some((c, exp)) if !c.is_empty() => {
            kept.cookie = c;
            kept.exp = exp;
        }
        _ => {
            if try_exp > kept.try_exp && kept.cookie.is_empty() && !kept.exp {
                kept.try_exp = try_exp;
            }
        }
    }
    if lost {
        kept.syn_loss += 1;
    } else {
        kept.syn_loss = 0;
    }
}

/// The record of an [`EV_FASTOPEN`]: what the SYN-ACK of `server` said.
pub(super) fn heard(server: IpAddress, mss: u32, bytes: &[u8]) {
    let (Some(&flags), Some(&try_exp)) = (bytes.first(), bytes.get(1)) else {
        return;
    };
    let cookie = &bytes[2..];
    let cookie = (!cookie.is_empty()).then(|| (cookie.to_vec(), flags & 1 != 0));
    cache_set(
        server,
        mss.min(u16::MAX as u32) as u16,
        cookie,
        flags & 2 != 0,
        try_exp,
    );
}

/// What a SYN of Fast Open to `server` says and carries, of `len` bytes
/// the program gave: the option (none for data without a cookie) and how
/// many of them (`tcp_send_syn_data`).
pub(super) struct Plan {
    pub(super) option: Option<(Vec<u8>, bool)>,
    pub(super) take: usize,
}

/// `tcp_fastopen_cookie_check` and the room `tcp_send_syn_data` finds.
/// `no_cookie` is the socket's `TCP_FASTOPEN_NO_COOKIE`, `user_mss` its
/// `TCP_MAXSEG`.
pub(super) fn plan(server: IpAddress, len: usize, no_cookie: bool, user_mss: Option<u32>) -> Plan {
    plan_on(path_mtu(server), server, len, no_cookie, user_mss)
}

/// The MTU of the card a packet to `server` leaves by: the one on its
/// network, else the one of the most particular route to it; Ethernet's
/// when no card says.
fn path_mtu(server: IpAddress) -> usize {
    let cards = kernel_hal::drivers::all_net().as_vec().clone();
    let cards = cards.iter().filter(|c| !c.is_loopback());
    let mut best: Option<(u8, usize)> = None;
    for card in cards {
        if card
            .get_ip_address()
            .iter()
            .any(|a| a.contains_addr(&server))
        {
            return card.get_mtu();
        }
        for route in card.get_routes() {
            let prefix = route.dst.prefix_len();
            if route.dst.contains_addr(&server) && best.is_none_or(|(p, _)| prefix > p) {
                best = Some((prefix, card.get_mtu()));
            }
        }
    }
    best.map_or(1500, |(_, mtu)| mtu)
}

/// [`plan`] for a path of `mtu` bytes.
fn plan_on(
    mtu: usize,
    server: IpAddress,
    len: usize,
    no_cookie: bool,
    user_mss: Option<u32>,
) -> Plan {
    let (mss, cookie, exp) = cache_get(server);
    // `tcp_mss_clamp` of the cached MSS (else ours), less the option
    // room. Ours is what the card's MTU leaves (`__tcp_mtu_to_mss`).
    let headers = match server {
        IpAddress::Ipv6(_) => 60,
        _ => 40,
    };
    let ours = (mtu.saturating_sub(headers).min(u16::MAX as usize)) as u32;
    // `tcp_send_syn_data`: the cached MSS, but no more than the path's.
    let mut clamp = mss.map_or(ours, |m| (m as u32).min(ours));
    if let Some(user) = user_mss {
        clamp = clamp.min(user);
    }
    let space = (clamp.max(48) as usize).saturating_sub(OPTION_SPACE);
    if flags() & CLIENT_NO_COOKIE != 0 || no_cookie {
        return Plan {
            option: None,
            take: len.min(space),
        };
    }
    if !cookie.is_empty() {
        return Plan {
            option: Some((cookie, exp)),
            take: len.min(space),
        };
    }
    // No cookie yet: the SYN asks for one and carries nothing.
    Plan {
        option: Some((Vec::new(), exp)),
        take: 0,
    }
}

/// Whether a `TCP_FASTOPEN_CONNECT` to `server` waits for the first
/// write to send its SYN (`tcp_fastopen_defer_connect`): a cookie to
/// send with it, or none needed.
pub(super) fn defers(server: IpAddress, no_cookie: bool) -> bool {
    flags() & CLIENT_NO_COOKIE != 0 || no_cookie || !cache_get(server).1.is_empty()
}

/// The text of a key of `tcp_fastopen_key` (`proc_tcp_fastopen_key`).
pub fn key_text(key: &[u8]) -> alloc::string::String {
    use core::fmt::Write;
    let mut s = alloc::string::String::new();
    for (i, w) in key.as_chunks::<4>().0.iter().enumerate() {
        let n = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        if i % 4 == 0 && i > 0 {
            s.push(',');
        } else if i > 0 {
            s.push('-');
        }
        let _ = write!(s, "{:08x}", n);
    }
    s
}

/// The bytes of the knob's text: a key, maybe a backup after a `,`.
pub fn key_bytes(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let parts: Vec<&str> = text.trim().split(',').collect();
    if parts.is_empty() || parts.len() > 2 {
        return None;
    }
    for part in parts {
        let words: Vec<&str> = part.split('-').collect();
        if words.len() != 4 {
            return None;
        }
        for w in words {
            let w = w.trim();
            if w.is_empty() || w.len() > 8 {
                return None;
            }
            let n = u32::from_str_radix(w, 16).ok()?;
            out.extend_from_slice(&n.to_le_bytes());
        }
    }
    Some(out)
}

impl ServedTcpSocket {
    /// `do_tcp_setsockopt` of the options of Fast Open; `None` for
    /// another.
    pub(super) fn fastopen_setsockopt(
        &self,
        level: usize,
        opt: usize,
        data: &[u8],
    ) -> Option<SysResult> {
        const IPPROTO_TCP: usize = 6;
        if level != IPPROTO_TCP
            || !matches!(
                opt,
                TCP_FASTOPEN | TCP_FASTOPEN_CONNECT | TCP_FASTOPEN_KEY | TCP_FASTOPEN_NO_COOKIE
            )
        {
            return None;
        }
        let phase = self.stream.inner.lock().phase;
        let closed_or_listening = matches!(phase, Phase::Fresh | Phase::Listening);
        if opt == TCP_FASTOPEN_KEY {
            // A key, or a key and its backup.
            if data.len() != KEY_LEN && data.len() != 2 * KEY_LEN {
                return Some(Err(LxError::EINVAL));
            }
            self.opts.lock().fo_key = Some(data.to_vec());
            self.tell_key();
            return Some(Ok(0));
        }
        if data.len() < 4 {
            return Some(Err(LxError::EINVAL));
        }
        let val = i32::from_ne_bytes([data[0], data[1], data[2], data[3]]);
        let mut opts = self.opts.lock();
        let kept = match opt {
            TCP_FASTOPEN if val >= 0 && closed_or_listening => {
                opts.fastopen = Some(val as u32);
                Ok(0)
            }
            TCP_FASTOPEN => Err(LxError::EINVAL),
            TCP_FASTOPEN_CONNECT if !(0..=1).contains(&val) => Err(LxError::EINVAL),
            TCP_FASTOPEN_CONNECT if flags() & CLIENT_ENABLE == 0 => Err(LxError::EOPNOTSUPP),
            TCP_FASTOPEN_CONNECT if phase == Phase::Fresh => {
                opts.fo_connect = val == 1;
                Ok(0)
            }
            TCP_FASTOPEN_CONNECT => Err(LxError::EINVAL),
            _ if !(0..=1).contains(&val) || !closed_or_listening => Err(LxError::EINVAL),
            _ => {
                opts.fo_no_cookie = val == 1;
                Ok(0)
            }
        };
        drop(opts);
        // A listener's, for the stack, which takes its SYNs.
        if kept.is_ok() && phase == Phase::Listening && opt != TCP_FASTOPEN_CONNECT {
            self.tell_opts(alloc::vec![(IPPROTO_TCP as u32, opt as u32, val)]);
        }
        Some(kept)
    }

    /// `do_tcp_getsockopt` of the options of Fast Open; `None` for
    /// another.
    pub(super) fn fastopen_getsockopt(&self, opt: usize) -> Option<LxResult<Vec<u8>>> {
        let opts = self.opts.lock();
        let int = |v: u32| Some(Ok(v.to_ne_bytes().to_vec()));
        match opt {
            TCP_FASTOPEN => int(opts.fastopen.unwrap_or(0)),
            TCP_FASTOPEN_CONNECT => int(opts.fo_connect as u32),
            TCP_FASTOPEN_NO_COOKIE => int(opts.fo_no_cookie as u32),
            // The socket's keys, else the machine's.
            TCP_FASTOPEN_KEY => Some(Ok(opts.fo_key.clone().unwrap_or_else(|| {
                crate::net::sysctl::get("ipv4", "tcp_fastopen_key")
                    .and_then(|text| key_bytes(&text))
                    .unwrap_or_default()
            }))),
            _ => None,
        }
    }

    /// Tell the stack the keys `TCP_FASTOPEN_KEY` gave a listener.
    pub(super) fn tell_key(&self) {
        let key = self.opts.lock().fo_key.clone();
        let listening = self.stream.inner.lock().phase == Phase::Listening;
        if let (Some(key), true) = (key, listening) {
            let m = sockopt_bytes_message(self.sock, 6, TCP_FASTOPEN_KEY as u32, &key);
            let _ = self.link.tell(m, true);
        }
    }

    /// The first write of a connect `TCP_FASTOPEN_CONNECT` deferred: its
    /// SYN goes now, with as much of `data` as it carries, which is what
    /// this answers.
    pub(super) fn deferred_go(&self, data: &[u8]) -> LxResult<usize> {
        let (connect, remote) = {
            let mut inner = self.stream.inner.lock();
            let connect = inner.deferred.take();
            self.stream.sync(&inner, Event::empty());
            (connect, inner.remote)
        };
        let (Some(connect), Some(remote)) = (connect, remote) else {
            return Err(LxError::EAGAIN);
        };
        let (no_cookie, user_mss, waits) = {
            let opts = self.opts.lock();
            (opts.fo_no_cookie, opts.maxseg, opts.fo_waits)
        };
        let plan = plan(remote.addr, data.len(), no_cookie, user_mss);
        let option = plan.option.as_ref().map(|(c, exp)| (&c[..], *exp));
        let m = fastopen_message(
            self.sock,
            option,
            &data[..plan.take],
            waits && plan.take < data.len(),
        );
        self.send_connect(Some(m), connect)?;
        Ok(plan.take)
    }

    /// [`Socket::fastopen_send`].
    pub(super) async fn fastopen_send_of(
        &self,
        data: &[u8],
        to: Option<Endpoint>,
        fastopen: bool,
        nonblock: bool,
    ) -> Option<SysResult> {
        let (phase, deferred, ss_connected) = {
            let inner = self.stream.inner.lock();
            (inner.phase, inner.deferred.is_some(), inner.ss_connected)
        };
        if !fastopen && !deferred {
            return None;
        }
        // A send that blocks waits for the connection it opens.
        self.opts.lock().fo_waits = !nonblock;
        // `tcp_sendmsg_fastopen`.
        if flags() & CLIENT_ENABLE == 0 {
            return Some(Err(LxError::EOPNOTSUPP));
        }
        // What the SYN took, once the connect is made if the send waits.
        let after = |took: usize| async move {
            if nonblock {
                if took > 0 {
                    Ok(took)
                } else {
                    Err(LxError::EINPROGRESS)
                }
            } else {
                self.connect_wait(true).await.map(|_| took)
            }
        };
        if deferred {
            return Some(match self.deferred_go(data) {
                Ok(took) => after(took).await,
                Err(e) => Err(e),
            });
        }
        match phase {
            Phase::Fresh => {
                // `tcp_v4_connect` of no address.
                let Some(to) = to else {
                    return Some(Err(LxError::EINVAL));
                };
                match self.connect_start(to, Fo::Data(data)) {
                    Err(e) => Some(Err(e)),
                    Ok(Start::Sent { took }) => Some(after(took).await),
                    // To this machine: made, and what was given goes as
                    // any send.
                    Ok(Start::Joined) => match self.connect_wait(true).await {
                        Ok(_) => None,
                        Err(e) => Some(Err(e)),
                    },
                    Ok(Start::Deferred | Start::Waits | Start::Made) => None,
                }
            }
            // `__inet_stream_connect` of one under way.
            Phase::Connecting if nonblock => Some(Err(LxError::EALREADY)),
            Phase::Connecting => match self.connect_wait(false).await {
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            },
            Phase::Open if ss_connected => Some(Err(LxError::EISCONN)),
            // A connection that no connect waited for: this send is the
            // one that finds it made, and goes as any.
            Phase::Open => {
                self.stream.inner.lock().ss_connected = true;
                None
            }
            Phase::Listening => Some(Err(LxError::EISCONN)),
            Phase::Over => None,
        }
    }
}

#[cfg(test)]
pub(super) fn reset_for_tests() {
    CACHE.lock().clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_follows_linux_s_tries_of_the_old_option() {
        // The cache is the machine's: no other test's resets it meanwhile.
        let _lock = crate::net::NET_TEST_LOCK.lock();
        // tcp/fastopen/client/fallback-exp-opt.pkt
        reset_for_tests();
        let server = IpAddress::Ipv4(Ipv4Address::new(192, 0, 2, 9));
        assert_eq!(
            plan(server, 1000, false, None).option,
            Some((Vec::new(), false))
        );
        // No cookie to the request: the old option next.
        heard(server, 1460, &[0, 1]);
        assert_eq!(
            plan(server, 1000, false, None).option,
            Some((Vec::new(), true))
        );
        // A cookie in it: kept in it.
        heard(server, 1460, &[1, 0, 0x12, 0x34, 0xab, 0xcd]);
        let p = plan(server, 1000, false, None);
        assert_eq!(p.option, Some((vec![0x12, 0x34, 0xab, 0xcd], true)));
        assert_eq!(p.take, 1000);
        // A cookie of the new option replaces it.
        heard(server, 1460, &[0, 0, 0xab, 0xcd, 0x56, 0x78]);
        assert_eq!(
            plan(server, 1000, false, None).option,
            Some((vec![0xab, 0xcd, 0x56, 0x78], false))
        );
        // client/nonblocking-sendto.pkt: 940 less the 40 of options.
        heard(server, 940, &[0, 0]);
        assert_eq!(plan(server, 2000, false, None).take, 900);
        forget_all();
        assert_eq!(plan(server, 2000, false, None).take, 0);
        // A second failure in the old option goes back to the new.
        heard(server, 1460, &[0, 1]);
        heard(server, 1460, &[0, 2]);
        assert_eq!(
            plan(server, 10, false, None).option,
            Some((Vec::new(), false))
        );
        heard(server, 1460, &[0, 1]);
        assert_eq!(
            plan(server, 10, false, None).option,
            Some((Vec::new(), false))
        );
    }

    /// `tcp_send_syn_data`: the data of a SYN is sized by the MSS the
    /// cache kept, but never past the path's own (packetdrill's
    /// fastopen/client/syn-data-mss.pkt: a cached 9000 on Ethernet).
    #[test]
    fn a_syn_carries_no_more_than_the_path_takes_whatever_the_cache_says() {
        // The cache is the machine's: no other test's resets it meanwhile.
        let _lock = crate::net::NET_TEST_LOCK.lock();
        let server = IpAddress::Ipv4(Ipv4Address::new(192, 0, 2, 77));
        heard(server, 9000, &[0, 0, 0x11, 0x22, 0x33, 0x44]);
        assert_eq!(plan(server, 20_000, false, None).take, 1460 - OPTION_SPACE);
        // A smaller cached MSS is the one followed.
        heard(server, 1000, &[0, 0]);
        assert_eq!(plan(server, 20_000, false, None).take, 1000 - OPTION_SPACE);
        let six = IpAddress::Ipv6(Ipv6Address::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 77));
        heard(six, 9000, &[0, 0, 0x11, 0x22, 0x33, 0x44]);
        assert_eq!(plan(six, 20_000, false, None).take, 1440 - OPTION_SPACE);
        // A card with a bigger MTU (packetdrill's ipv6 variant, 1520):
        // the room its MSS leaves.
        assert_eq!(
            plan_on(1520, six, 20_000, false, None).take,
            1460 - OPTION_SPACE
        );
        forget(server);
        forget(six);
    }

    #[test]
    fn keys_read_and_say_as_the_knob() {
        let b = key_bytes("a1a1a1a1-b2b2b2b2-c3c3c3c3-d4d4d4d4").unwrap();
        assert_eq!(b[..4], [0xa1; 4]);
        assert_eq!(key_text(&b), "a1a1a1a1-b2b2b2b2-c3c3c3c3-d4d4d4d4");
        let two = key_bytes("1-2-3-4,5-6-7-8").unwrap();
        assert_eq!(two.len(), 32);
        assert_eq!(
            key_text(&two),
            "00000001-00000002-00000003-00000004,00000005-00000006-00000007-00000008"
        );
        assert!(key_bytes("1-2-3").is_none());
        assert!(key_bytes("1-2-3-123456789").is_none());
    }
}
