//! How much of a shared limit each visitor holds, so that one of them cannot take all of it.
//!
//! One visitor may have about half of each limit. That is generous on purpose: many people can
//! share an address behind a mobile network, an office or a CDN.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::oneshot;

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
pub struct Shares(Mutex<HashMap<IpAddr, Held>>);

#[derive(Default)]
struct Held {
    n: usize,
    /// Who gets the next one that is given back, in order. Only while `n` is at its most.
    waiting: VecDeque<oneshot::Sender<Share>>,
}

impl Shares {
    fn held(&self) -> MutexGuard<'_, HashMap<IpAddr, Held>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One more for the visitor at `ip`, unless they hold `most` already.
    pub fn take(self: &Arc<Self>, ip: IpAddr, most: usize) -> Option<Share> {
        let visitor = visitor(ip);
        match self.held().entry(visitor) {
            Entry::Occupied(e) if e.get().n >= most => return None,
            Entry::Vacant(_) if most == 0 => return None,
            e => e.or_default().n += 1,
        }
        Some(Share { of: self.clone(), visitor })
    }

    /// The same, but wait until one is given back if need be, behind those who already wait.
    /// `None`, and at once, if `queue` of them do. Dropping this future leaves the queue.
    pub(crate) async fn wait(self: &Arc<Self>, ip: IpAddr, most: usize, queue: usize) -> Option<Share> {
        let visitor = visitor(ip);
        let turn = {
            let mut held = self.held();
            let theirs = held.entry(visitor).or_default();
            if theirs.n < most {
                theirs.n += 1;
                None
            } else {
                theirs.waiting.retain(|w| !w.is_closed()); // those who have left
                if theirs.waiting.len() >= queue {
                    return None;
                }
                let (next, turn) = oneshot::channel();
                theirs.waiting.push_back(next);
                Some(turn)
            }
        };
        match turn {
            None => Some(Share { of: self.clone(), visitor }),
            Some(turn) => turn.await.ok(),
        }
    }

    #[cfg(test)]
    pub(crate) fn visitors(&self) -> usize {
        self.held().len()
    }
}

/// Given back when dropped, or handed to whoever waits for it.
pub struct Share {
    of: Arc<Shares>,
    pub(crate) visitor: IpAddr,
}

impl Drop for Share {
    fn drop(&mut self) {
        let mut held = self.of.held();
        let Entry::Occupied(mut theirs) = held.entry(self.visitor) else { return };
        while let Some(next) = theirs.get_mut().waiting.pop_front() {
            if !next.is_closed() {
                drop(held);
                // If they leave at this very moment it is dropped there, and so goes to the next.
                let _ = next.send(Share { of: self.of.clone(), visitor: self.visitor });
                return;
            }
        }
        theirs.get_mut().n -= 1;
        if theirs.get().n == 0 {
            theirs.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::ready;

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

    #[test]
    fn whoever_waits_longest_is_next_and_whoever_leaves_is_skipped() {
        let shares = Arc::<Shares>::default();
        let ip = "192.0.2.1".parse().unwrap();
        let wait = || Box::pin(shares.wait(ip, 1, 3));
        let held = ready(&mut wait()).unwrap().expect("nobody has it yet");
        let (mut left, mut first, mut second) = (wait(), wait(), wait());
        assert!([&mut left, &mut first, &mut second].into_iter().all(|f| ready(f).is_none()));
        assert!(ready(&mut wait()).unwrap().is_none(), "only three may wait");
        drop(left);
        let mut third = wait();
        assert!(ready(&mut third).is_none(), "one has left, so there is room for another");

        drop(held);
        assert!(shares.take(ip, 1).is_none(), "nobody gets in front of those who wait");
        assert!(ready(&mut second).is_none());
        drop(first); // it was their turn, but they leave before they notice
        assert!(ready(&mut third).is_none());
        let held = ready(&mut second).unwrap().unwrap();
        drop(third);
        drop(held);
        assert_eq!(shares.visitors(), 0, "nothing is left behind");
    }
}
