// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `--interface`: an IPv4 address, or the name of a network interface whose address the engine
//! takes and follows. Pure: the listing of the machine's interfaces is given to each call.
//!
//! **Which address of a named interface.** The one in use while the interface still holds it,
//! unless that one is link-local (169.254.0.0/16, taken when no DHCP server answered) and the
//! interface now holds another: a routable address is then taken in its place. With none in use,
//! the first routable address the system lists, else the first link-local one.
//!
//! **Following it.** The engine looks every [`CHECK_MS`] and takes a new address only once two
//! looks running agree on it ([`Follow`]), so that the moment of a DHCP renewal, while the old
//! address is gone and the new one not yet listed, is no change. An interface with no address at
//! all (a cable pulled) is no change either: the engine waits for it as it did before, and goes
//! on on the address that comes back if it is the same one.

use std::fmt;
use std::net::Ipv4Addr;

/// How often a named interface's address is looked at.
pub const CHECK_MS: u64 = 2_000;

/// The longest interface name taken (Linux allows 15 bytes, Windows' adapter names are longer).
const MAX_NAME: usize = 256;

/// What `--interface` was given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InterfaceArg {
    /// An address: used as it is, never changed.
    Address(Ipv4Addr),
    /// An interface's name: its address is taken, and followed.
    Name(String),
}

impl fmt::Display for InterfaceArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InterfaceArg::Address(a) => write!(f, "{a}"),
            InterfaceArg::Name(n) => write!(f, "{n}"),
        }
    }
}

/// Reads `--interface`: an IPv4 address when it is one, else a name.
pub fn parse(text: &str) -> Result<InterfaceArg, String> {
    if let Ok(a) = text.parse::<Ipv4Addr>() {
        return Ok(InterfaceArg::Address(a));
    }
    if text.is_empty() || text.len() > MAX_NAME || text.chars().any(char::is_control) {
        return Err(
            "give an IPv4 address, or the name of a network interface (as the system lists it)"
                .to_string(),
        );
    }
    Ok(InterfaceArg::Name(text.to_string()))
}

/// The addresses the interface named `name` holds in `listing` (names and addresses, in the
/// system's order).
pub fn addresses_of(name: &str, listing: &[(String, Ipv4Addr)]) -> Vec<Ipv4Addr> {
    listing
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, a)| *a)
        .collect()
}

/// The address to use of those `held`, while `current` is in use (see the module's rule).
pub fn pick(current: Option<Ipv4Addr>, held: &[Ipv4Addr]) -> Option<Ipv4Addr> {
    let routable = held.iter().copied().find(|a| !a.is_link_local());
    match current {
        Some(c) if held.contains(&c) => {
            if c.is_link_local() {
                Some(routable.unwrap_or(c))
            } else {
                Some(c)
            }
        }
        _ => routable.or_else(|| held.first().copied()),
    }
}

/// The address to start on, when there is one now: an address given is there when the machine
/// holds it (every address, and loopback, are always there); a name gives [`pick`]'s choice.
pub fn resolve(arg: &InterfaceArg, listing: &[(String, Ipv4Addr)]) -> Option<Ipv4Addr> {
    match arg {
        InterfaceArg::Address(a) => {
            (a.is_unspecified() || a.is_loopback() || listing.iter().any(|(_, held)| held == a))
                .then_some(*a)
        }
        InterfaceArg::Name(n) => pick(None, &addresses_of(n, listing)),
    }
}

/// Follows a named interface's address: told each look's listing, it says when the address
/// should change.
#[derive(Debug)]
pub struct Follow {
    current: Ipv4Addr,
    /// A different address seen at the last look, waiting for a second look to agree.
    seen: Option<Ipv4Addr>,
}

impl Follow {
    pub fn new(current: Ipv4Addr) -> Follow {
        Follow {
            current,
            seen: None,
        }
    }

    /// One look: Some(new address) when two looks running have agreed on one other than the
    /// current one; None otherwise (no change, no address at all, or a first sight).
    pub fn look(&mut self, name: &str, listing: &[(String, Ipv4Addr)]) -> Option<Ipv4Addr> {
        let held = addresses_of(name, listing);
        let want = match pick(Some(self.current), &held) {
            Some(w) if w != self.current => w,
            // The same address, or none at all.
            _ => {
                self.seen = None;
                return None;
            }
        };
        if self.seen == Some(want) {
            self.seen = None;
            self.current = want;
            Some(want)
        } else {
            self.seen = Some(want);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);
    const B: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 20);
    /// A link-local address (169.254.0.0/16), written as a number.
    const LL: Ipv4Addr = Ipv4Addr::from_bits(0xA9FE_0709);

    fn listing(entries: &[(&str, Ipv4Addr)]) -> Vec<(String, Ipv4Addr)> {
        entries.iter().map(|(n, a)| (n.to_string(), *a)).collect()
    }

    #[test]
    fn an_address_or_a_name_is_taken() {
        assert_eq!(parse("192.0.2.10"), Ok(InterfaceArg::Address(A)));
        assert_eq!(parse("eth0"), Ok(InterfaceArg::Name("eth0".into())));
        assert_eq!(
            parse("Ethernet 2"),
            Ok(InterfaceArg::Name("Ethernet 2".into()))
        );
        assert!(parse("").is_err());
        assert!(parse("eth\n0").is_err());
        assert!(parse(&"x".repeat(MAX_NAME + 1)).is_err());
    }

    #[test]
    fn a_name_gives_a_routable_address_first() {
        let l = listing(&[("eth0", LL), ("wlan0", B), ("eth0", A)]);
        assert_eq!(addresses_of("eth0", &l), [LL, A]);
        assert_eq!(resolve(&InterfaceArg::Name("eth0".into()), &l), Some(A));
        assert_eq!(resolve(&InterfaceArg::Name("eth1".into()), &l), None);
        // Link-local only: that one.
        let l = listing(&[("eth0", LL)]);
        assert_eq!(resolve(&InterfaceArg::Name("eth0".into()), &l), Some(LL));
    }

    #[test]
    fn an_address_is_there_only_when_held() {
        let l = listing(&[("eth0", A)]);
        assert_eq!(resolve(&InterfaceArg::Address(A), &l), Some(A));
        assert_eq!(resolve(&InterfaceArg::Address(B), &l), None);
        for always in [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED] {
            assert_eq!(resolve(&InterfaceArg::Address(always), &[]), Some(always));
        }
    }

    #[test]
    fn the_address_in_use_is_kept_unless_it_is_link_local() {
        assert_eq!(pick(Some(A), &[B, A]), Some(A));
        assert_eq!(pick(Some(LL), &[LL, B]), Some(B));
        assert_eq!(pick(Some(LL), &[LL]), Some(LL));
        assert_eq!(pick(Some(A), &[LL, B]), Some(B));
        assert_eq!(pick(Some(A), &[]), None);
    }

    #[test]
    fn a_new_address_is_followed_once_two_looks_agree() {
        let mut f = Follow::new(A);
        let same = listing(&[("eth0", A)]);
        let moved = listing(&[("eth0", B)]);
        assert_eq!(f.look("eth0", &same), None);
        // DHCP renewal to another address: the first look waits, the second takes it.
        assert_eq!(f.look("eth0", &moved), None);
        assert_eq!(f.look("eth0", &moved), Some(B));
        assert_eq!(f.look("eth0", &moved), None, "taken once");
        // A cable pulled: no address is no change, and the same one back is no change.
        assert_eq!(f.look("eth0", &[]), None);
        assert_eq!(f.look("eth0", &[]), None);
        assert_eq!(f.look("eth0", &moved), None);
        // A change seen once, then gone, is forgotten.
        assert_eq!(f.look("eth0", &same), None);
        assert_eq!(f.look("eth0", &moved), None);
        assert_eq!(f.look("eth0", &same), None);
    }

    #[test]
    fn link_local_fallback_then_dhcp_is_followed_both_ways() {
        let mut f = Follow::new(A);
        let fallback = listing(&[("eth0", LL)]);
        assert_eq!(f.look("eth0", &fallback), None);
        assert_eq!(f.look("eth0", &fallback), Some(LL));
        let both = listing(&[("eth0", LL), ("eth0", A)]);
        assert_eq!(f.look("eth0", &both), None);
        assert_eq!(f.look("eth0", &both), Some(A));
    }
}
