//! Finds receivers on the home network.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::time::Duration;

use crate::{Client, Error};

/// Devices on a home network answer much sooner, or wake up within this time.
const ANSWER_TIMEOUT: Duration = Duration::from_millis(1500);
/// Some devices accept connections and then never reply.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub address: String,
    /// The brand and model, unless the receiver only tells after a login.
    pub name: Option<String>,
}

/// Tries every address near this computer's own, and gives the receivers
/// among them to `found` as they answer. Returns after a few seconds, once all
/// had their chance. Never looks beyond a private network.
pub fn discover(found: impl Fn(Found) + Sync) {
    let Some(own) = own_address() else {
        return;
    };
    let found = &found;
    std::thread::scope(|scope| {
        for address in neighbours(own) {
            scope.spawn(move || {
                if let Some(receiver) = examine(address) {
                    found(receiver);
                }
            });
        }
    });
}

/// This computer's address on the network that leads elsewhere.
fn own_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // Nothing is sent: this only makes the system choose a route. The address
    // is one reserved for documentation.
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(address) => Some(address),
        IpAddr::V6(_) => None,
    }
}

/// The other addresses that share the first three numbers, as nearly all homes
/// have. None for public addresses, which belong to other people.
fn neighbours(own: Ipv4Addr) -> impl Iterator<Item = Ipv4Addr> {
    let [a, b, c, d] = own.octets();
    (1..=254)
        .filter(move |last| own.is_private() && *last != d)
        .map(move |last| Ipv4Addr::new(a, b, c, last))
}

fn examine(address: Ipv4Addr) -> Option<Found> {
    let socket = SocketAddr::from((address, 80));
    drop(TcpStream::connect_timeout(&socket, ANSWER_TIMEOUT).ok()?);
    let address = address.to_string();
    let client = Client::new(&address).with_limit(REQUEST_TIMEOUT);
    let name = match client.device() {
        Ok(name) => Some(name),
        Err(Error::Password { openwebif: true }) => None,
        // Routers and cameras ask for passwords too, but do not stream here.
        Err(Error::Password { openwebif: false }) if client.check_streams().is_ok() => None,
        Err(_) => return None,
    };
    Some(Found { address, name })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_only_the_own_private_network() {
        let near: Vec<_> = neighbours(Ipv4Addr::new(192, 168, 1, 137)).collect();
        assert_eq!(near.len(), 253);
        assert!(near.contains(&Ipv4Addr::new(192, 168, 1, 1)));
        assert!(!near.contains(&Ipv4Addr::new(192, 168, 1, 137)));
        assert_eq!(neighbours(Ipv4Addr::new(203, 0, 113, 7)).count(), 0);
        assert_eq!(neighbours(Ipv4Addr::LOCALHOST).count(), 0);
    }
}
