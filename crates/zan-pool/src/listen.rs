//! Sockets for clients.

use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::pool::Pool;

/// Where a pool listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    /// A socket in the file system. Only its owner can use it.
    Unix(PathBuf),
    /// A port of this computer. 0 is a free port.
    Tcp(u16),
}

impl Address {
    /// Read `unix:PATH` or `tcp:127.0.0.1:PORT`.
    pub fn parse(text: &str) -> Result<Address, String> {
        if let Some(file) = text.strip_prefix("unix:") {
            return if file.is_empty() {
                Err("the path is missing: unix:PATH".to_owned())
            } else {
                Ok(Address::Unix(PathBuf::from(file)))
            };
        }
        let Some(address) = text.strip_prefix("tcp:") else {
            return Err("it must be unix:PATH or tcp:127.0.0.1:PORT".to_owned());
        };
        let port = address
            .strip_prefix("127.0.0.1:")
            .or_else(|| address.strip_prefix("localhost:"));
        match port.map(str::parse) {
            Some(Ok(port)) => Ok(Address::Tcp(port)),
            Some(Err(_)) => Err("the port must be a number from 0 to 65535".to_owned()),
            // A client can run any program, because Lean can.
            None => Err(
                "a pool listens only on 127.0.0.1, because a client can run programs here"
                    .to_owned(),
            ),
        }
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Address::Unix(file) => write!(f, "unix:{}", file.display()),
            Address::Tcp(port) => write!(f, "tcp:127.0.0.1:{port}"),
        }
    }
}

/// An open socket.
#[derive(Debug)]
pub struct Listener {
    address: Address,
    socket: Socket,
}

#[derive(Debug)]
enum Socket {
    #[cfg(unix)]
    Unix(UnixListener),
    Tcp(TcpListener),
}

type Halves = (Box<dyn Read + Send>, Box<dyn Write + Send>);

impl Listener {
    /// Open `address`. A socket file that no process uses is replaced.
    pub fn bind(address: &Address) -> io::Result<Listener> {
        match address {
            #[cfg(unix)]
            Address::Unix(file) => Ok(Listener {
                address: address.clone(),
                socket: Socket::Unix(bind_file(file)?),
            }),
            #[cfg(not(unix))]
            Address::Unix(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this system has no such sockets, use tcp:127.0.0.1:PORT",
            )),
            Address::Tcp(port) => {
                let socket = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, *port)))?;
                Ok(Listener {
                    address: Address::Tcp(socket.local_addr()?.port()),
                    socket: Socket::Tcp(socket),
                })
            }
        }
    }

    /// The address, with the real port.
    #[must_use]
    pub fn address(&self) -> &Address {
        &self.address
    }

    /// Remove the socket file.
    pub fn close(&self) {
        if let Address::Unix(file) = &self.address {
            let _ = zan_fs::remove_file(file);
        }
    }

    fn accept(&self) -> io::Result<Halves> {
        match &self.socket {
            #[cfg(unix)]
            Socket::Unix(socket) => {
                let (stream, _) = socket.accept()?;
                Ok((Box::new(stream.try_clone()?), Box::new(stream)))
            }
            Socket::Tcp(socket) => {
                let (stream, _) = socket.accept()?;
                // An answer is one write, so do not wait for more.
                stream.set_nodelay(true)?;
                Ok((Box::new(stream.try_clone()?), Box::new(stream)))
            }
        }
    }
}

#[cfg(unix)]
fn bind_file(file: &std::path::Path) -> io::Result<UnixListener> {
    use std::os::unix::fs::FileTypeExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    let is_socket = std::fs::symlink_metadata(file).is_ok_and(|meta| meta.file_type().is_socket());
    let is_dead =
        || UnixStream::connect(file).is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused);
    if is_socket && is_dead() {
        zan_fs::remove_file(file)?;
    }
    let socket = UnixListener::bind(file)?;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))?;
    Ok(socket)
}

impl Pool {
    /// Answer the clients of `listener`. Each connection has its own
    /// environments and proof states. This does not return.
    pub fn listen(self: &Arc<Self>, listener: &Listener) {
        loop {
            match listener.accept() {
                Ok((input, output)) => {
                    let pool = Arc::clone(self);
                    // The end of a connection is no error of the pool. A
                    // browser sends no JSON, so it cannot run a command.
                    std::thread::spawn(move || {
                        let _ = pool.serve(BufReader::new(input), output, true);
                    });
                }
                // For example, too many open files.
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_a_file_or_a_port_of_this_computer() {
        let parse = |text| Address::parse(text).ok();
        assert_eq!(parse("unix:a/b"), Some(Address::Unix("a/b".into())));
        assert_eq!(parse("tcp:127.0.0.1:80"), Some(Address::Tcp(80)));
        assert_eq!(parse("tcp:localhost:0"), Some(Address::Tcp(0)));
        for text in [
            "",
            "unix:",
            "8000",
            "tcp:8000",
            "tcp:0.0.0.0:80",
            "tcp:127.0.0.1:x",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
        let text = "tcp:127.0.0.1:80";
        assert_eq!(parse(text).unwrap().to_string(), text);
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_file_that_nobody_uses_is_replaced() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("pool");
        drop(UnixListener::bind(&file).unwrap());
        let address = Address::Unix(file.clone());
        let listener = Listener::bind(&address).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // This one is in use.
        assert!(Listener::bind(&address).is_err());
        listener.close();
        assert!(!file.exists());

        std::fs::write(&file, "text").unwrap();
        assert!(Listener::bind(&address).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"text");
    }
}
