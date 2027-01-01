//! How much of a shared limit each visitor holds, so that one of them cannot take all of it.
//!
//! One visitor may have about half of each limit. That is generous on purpose: many people can
//! share an address behind a mobile network, an office or a CDN.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, MutexGuard};

/// The part of an address that stands for one visitor: all of an IPv4 address, and the first half
/// of an IPv6 one, because whoever has one address there has the whole /64.
pub(crate) fn visitor(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & (!0 << 64))),
        v4 => v4,
    }
}

/// Only visitors who hold something are in here, so it is never larger than the limit it guards.
#[derive(Default)]
pub struct Shares(Mutex<HashMap<IpAddr, usize>>);

impl Shares {
    fn held(&self) -> MutexGuard<'_, HashMap<IpAddr, usize>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One more for the visitor at `ip`, unless they hold `most` already.
    pub fn take(self: &Arc<Self>, ip: IpAddr, most: usize) -> Option<Share> {
        let visitor = visitor(ip);
        match self.held().entry(visitor) {
            Entry::Occupied(e) if *e.get() >= most => return None,
            Entry::Occupied(mut e) => *e.get_mut() += 1,
            Entry::Vacant(_) if most == 0 => return None,
            Entry::Vacant(e) => _ = e.insert(1),
        }
        Some(Share { of: self.clone(), visitor })
    }

    #[cfg(test)]
    pub(crate) fn visitors(&self) -> usize {
        self.held().len()
    }
}

/// Given back when dropped.
pub struct Share {
    of: Arc<Shares>,
    pub(crate) visitor: IpAddr,
}

impl Drop for Share {
    fn drop(&mut self) {
        if let Entry::Occupied(mut e) = self.of.held().entry(self.visitor) {
            *e.get_mut() -= 1;
            if *e.get() == 0 {
                e.remove();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_visitor_gets_a_share_and_no_more_and_leaves_nothing_behind() {
        let shares = Arc::<Shares>::default();
        let take = |ip: &str| shares.take(ip.parse().unwrap(), 2);
        let (a, _b) = (take("192.0.2.1").unwrap(), take("::ffff:192.0.2.1").unwrap());
        assert!(take("192.0.2.1").is_none(), "the same IPv4 address, however it is written");
        let other = take("192.0.2.2");
        assert!(other.is_some());
        drop(a);
        let again = take("192.0.2.1");
        assert!(again.is_some(), "one was given back");

        // A whole /64 is one visitor, the next one is another.
        let v6 = [take("2001:db8:0:1::1"), take("2001:db8:0:1:ffff::2")];
        assert!(v6.iter().all(Option::is_some) && take("2001:db8:0:1:abcd::3").is_none());
        assert!(take("2001:db8:0:2::1").is_some());

        assert_eq!(shares.visitors(), 3);
        drop((again, _b, other, v6));
        assert_eq!(shares.visitors(), 0, "nobody is remembered");
    }
}
