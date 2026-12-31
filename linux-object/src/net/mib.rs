//! `/proc/net/netstat` and `/proc/net/snmp`: the counters of the
//! machine's network (`net/ipv4/proc.c`), as `nstat` and `netstat -s`
//! read them. A stack that runs as a process keeps its own and says them
//! ([`heard`], from its `EV_MIB`); one that is not counted says 0, as a
//! machine where nothing happened does.

use alloc::collections::BTreeMap;
use alloc::string::String;
use core::fmt::Write;
use lock::Mutex;

/// The counters said so far, by Linux's names (`TcpExt` ones bare, the
/// others with their table's: `TcpInSegs`).
static COUNTERS: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

/// `TcpExt` of `/proc/net/netstat`, in Linux's order (`snmp4_net_list`).
const TCP_EXT: &[&str] = &[
    "SyncookiesSent",
    "SyncookiesRecv",
    "SyncookiesFailed",
    "EmbryonicRsts",
    "PruneCalled",
    "RcvPruned",
    "OfoPruned",
    "OutOfWindowIcmps",
    "LockDroppedIcmps",
    "ArpFilter",
    "TW",
    "TWRecycled",
    "TWKilled",
    "PAWSActive",
    "PAWSEstab",
    "BeyondWindow",
    "TSEcrRejected",
    "PAWSOldAck",
    "PAWSTimewait",
    "DelayedACKs",
    "DelayedACKLocked",
    "DelayedACKLost",
    "ListenOverflows",
    "ListenDrops",
    "TCPHPHits",
    "TCPPureAcks",
    "TCPHPAcks",
    "TCPRenoRecovery",
    "TCPSackRecovery",
    "TCPSACKReneging",
    "TCPSACKReorder",
    "TCPRenoReorder",
    "TCPTSReorder",
    "TCPFullUndo",
    "TCPPartialUndo",
    "TCPDSACKUndo",
    "TCPLossUndo",
    "TCPLostRetransmit",
    "TCPRenoFailures",
    "TCPSackFailures",
    "TCPLossFailures",
    "TCPFastRetrans",
    "TCPSlowStartRetrans",
    "TCPTimeouts",
    "TCPLossProbes",
    "TCPLossProbeRecovery",
    "TCPRenoRecoveryFail",
    "TCPSackRecoveryFail",
    "TCPRcvCollapsed",
    "TCPBacklogCoalesce",
    "TCPDSACKOldSent",
    "TCPDSACKOfoSent",
    "TCPDSACKRecv",
    "TCPDSACKOfoRecv",
    "TCPAbortOnData",
    "TCPAbortOnClose",
    "TCPAbortOnMemory",
    "TCPAbortOnTimeout",
    "TCPAbortOnLinger",
    "TCPAbortFailed",
    "TCPMemoryPressures",
    "TCPMemoryPressuresChrono",
    "TCPSACKDiscard",
    "TCPDSACKIgnoredOld",
    "TCPDSACKIgnoredNoUndo",
    "TCPSpuriousRTOs",
    "TCPMD5NotFound",
    "TCPMD5Unexpected",
    "TCPMD5Failure",
    "TCPSackShifted",
    "TCPSackMerged",
    "TCPSackShiftFallback",
    "TCPBacklogDrop",
    "PFMemallocDrop",
    "TCPMinTTLDrop",
    "TCPDeferAcceptDrop",
    "IPReversePathFilter",
    "TCPTimeWaitOverflow",
    "TCPReqQFullDoCookies",
    "TCPReqQFullDrop",
    "TCPRetransFail",
    "TCPRcvCoalesce",
    "TCPOFOQueue",
    "TCPOFODrop",
    "TCPOFOMerge",
    "TCPChallengeACK",
    "TCPSYNChallenge",
    "TCPFastOpenActive",
    "TCPFastOpenActiveFail",
    "TCPFastOpenPassive",
    "TCPFastOpenPassiveFail",
    "TCPFastOpenListenOverflow",
    "TCPFastOpenCookieReqd",
    "TCPFastOpenBlackhole",
    "TCPSpuriousRtxHostQueues",
    "BusyPollRxPackets",
    "TCPAutoCorking",
    "TCPFromZeroWindowAdv",
    "TCPToZeroWindowAdv",
    "TCPWantZeroWindowAdv",
    "TCPSynRetrans",
    "TCPOrigDataSent",
    "TCPHystartTrainDetect",
    "TCPHystartTrainCwnd",
    "TCPHystartDelayDetect",
    "TCPHystartDelayCwnd",
    "TCPACKSkippedSynRecv",
    "TCPACKSkippedPAWS",
    "TCPACKSkippedSeq",
    "TCPACKSkippedFinWait2",
    "TCPACKSkippedTimeWait",
    "TCPACKSkippedChallenge",
    "TCPWinProbe",
    "TCPKeepAlive",
    "TCPMTUPFail",
    "TCPMTUPSuccess",
    "TCPDelivered",
    "TCPDeliveredCE",
    "TCPAckCompressed",
    "TCPZeroWindowDrop",
    "TCPRcvQDrop",
    "TCPWqueueTooBig",
    "TCPFastOpenPassiveAltKey",
    "TcpTimeoutRehash",
    "TcpDuplicateDataRehash",
    "TCPDSACKRecvSegs",
    "TCPDSACKIgnoredDubious",
    "TCPMigrateReqSuccess",
    "TCPMigrateReqFailure",
    "TCPPLBRehash",
    "TCPAORequired",
    "TCPAOBad",
    "TCPAOKeyNotFound",
    "TCPAOGood",
    "TCPAODroppedIcmps",
];

/// `IpExt` (`snmp4_ipextstats_list`).
const IP_EXT: &[&str] = &[
    "InNoRoutes",
    "InTruncatedPkts",
    "InMcastPkts",
    "OutMcastPkts",
    "InBcastPkts",
    "OutBcastPkts",
    "InOctets",
    "OutOctets",
    "InMcastOctets",
    "OutMcastOctets",
    "InBcastOctets",
    "OutBcastOctets",
    "InCsumErrors",
    "InNoECTPkts",
    "InECT1Pkts",
    "InECT0Pkts",
    "InCEPkts",
    "ReasmOverlaps",
];

/// What `EV_MIB` says: each counter as its name's length (`u8`), the name
/// and its value (`u64`, little-endian), the stack's whole count.
pub fn heard(mut said: &[u8]) {
    let mut counters = COUNTERS.lock();
    while let Some((&len, rest)) = said.split_first() {
        let len = len as usize;
        if rest.len() < len + 8 {
            return;
        }
        let Ok(name) = core::str::from_utf8(&rest[..len]) else {
            return;
        };
        let mut value = [0u8; 8];
        value.copy_from_slice(&rest[len..len + 8]);
        counters.insert(name.into(), u64::from_le_bytes(value));
        said = &rest[len + 8..];
    }
}

/// One table: its names on a line and their values on the next.
fn table(out: &mut String, title: &str, names: &[&str], value: impl Fn(&str) -> i64) {
    let _ = write!(out, "{title}:");
    for name in names {
        let _ = write!(out, " {name}");
    }
    let _ = write!(out, "\n{title}:");
    for name in names {
        let _ = write!(out, " {}", value(name));
    }
    out.push('\n');
}

fn counted(counters: &BTreeMap<String, u64>, name: &str) -> i64 {
    counters.get(name).copied().unwrap_or(0) as i64
}

/// `/proc/net/netstat` (`netstat_seq_show`).
pub fn netstat() -> String {
    let counters = COUNTERS.lock();
    let mut out = String::new();
    table(&mut out, "TcpExt", TCP_EXT, |n| counted(&counters, n));
    let ip = |n: &str| counted(&counters, &alloc::format!("Ip{n}"));
    table(&mut out, "IpExt", IP_EXT, ip);
    out
}

/// `/proc/net/snmp` (`snmp_seq_show`).
pub fn snmp() -> String {
    const IP: &[&str] = &[
        "Forwarding",
        "DefaultTTL",
        "InReceives",
        "InHdrErrors",
        "InAddrErrors",
        "ForwDatagrams",
        "InUnknownProtos",
        "InDiscards",
        "InDelivers",
        "OutRequests",
        "OutDiscards",
        "OutNoRoutes",
        "ReasmTimeout",
        "ReasmReqds",
        "ReasmOKs",
        "ReasmFails",
        "FragOKs",
        "FragFails",
        "FragCreates",
        "OutTransmits",
    ];
    const ICMP: &[&str] = &[
        "InMsgs",
        "InErrors",
        "InCsumErrors",
        "InDestUnreachs",
        "InTimeExcds",
        "InParmProbs",
        "InSrcQuenchs",
        "InRedirects",
        "InEchos",
        "InEchoReps",
        "InTimestamps",
        "InTimestampReps",
        "InAddrMasks",
        "InAddrMaskReps",
        "OutMsgs",
        "OutErrors",
        "OutRateLimitGlobal",
        "OutRateLimitHost",
        "OutDestUnreachs",
        "OutTimeExcds",
        "OutParmProbs",
        "OutSrcQuenchs",
        "OutRedirects",
        "OutEchos",
        "OutEchoReps",
        "OutTimestamps",
        "OutTimestampReps",
        "OutAddrMasks",
        "OutAddrMaskReps",
    ];
    const TCP: &[&str] = &[
        "RtoAlgorithm",
        "RtoMin",
        "RtoMax",
        "MaxConn",
        "ActiveOpens",
        "PassiveOpens",
        "AttemptFails",
        "EstabResets",
        "CurrEstab",
        "InSegs",
        "OutSegs",
        "RetransSegs",
        "InErrs",
        "OutRsts",
        "InCsumErrors",
    ];
    const UDP: &[&str] = &[
        "InDatagrams",
        "NoPorts",
        "InErrors",
        "OutDatagrams",
        "RcvbufErrors",
        "SndbufErrors",
        "InCsumErrors",
        "IgnoredMulti",
        "MemErrors",
    ];
    let counters = COUNTERS.lock();
    let of = |table: &str, n: &str| counted(&counters, &alloc::format!("{table}{n}"));
    let mut out = String::new();
    // `ip_forward` and `ip_default_ttl`, the way Linux says them (1 is
    // forwarding, 2 is not).
    let forwarding = crate::net::sysctl::int("ipv4", "ip_forward").unwrap_or(0) != 0;
    let ttl = crate::net::sysctl::int("ipv4", "ip_default_ttl").unwrap_or(64);
    table(&mut out, "Ip", IP, |n| match n {
        "Forwarding" => {
            if forwarding {
                1
            } else {
                2
            }
        }
        "DefaultTTL" => ttl,
        _ => of("Ip", n),
    });
    table(&mut out, "Icmp", ICMP, |n| of("Icmp", n));
    // `tcp_mib_list`: the RTO's algorithm (1, "other"), its least and
    // most in ms, and no fixed most of connections.
    table(&mut out, "Tcp", TCP, |n| match n {
        "RtoAlgorithm" => 1,
        "RtoMin" => 200,
        "RtoMax" => 120000,
        "MaxConn" => -1,
        _ => of("Tcp", n),
    });
    table(&mut out, "Udp", UDP, |n| of("Udp", n));
    table(&mut out, "UdpLite", UDP, |n| of("UdpLite", n));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_counter_said_is_shown_in_its_place() {
        let mut said = alloc::vec![16u8];
        said.extend_from_slice(b"OutOfWindowIcmps");
        said.extend_from_slice(&3u64.to_le_bytes());
        heard(&said);
        let text = netstat();
        let mut lines = text.lines();
        let names: alloc::vec::Vec<&str> = lines.next().unwrap().split(' ').collect();
        let values: alloc::vec::Vec<&str> = lines.next().unwrap().split(' ').collect();
        let at = names.iter().position(|n| *n == "OutOfWindowIcmps").unwrap();
        assert_eq!(values[at], "3");
        assert_eq!(names.len(), values.len());
        assert!(snmp().starts_with("Ip: Forwarding"));
    }
}
