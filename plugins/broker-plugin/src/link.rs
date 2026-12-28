//! Many TCP connections over one pipe, such as the input and output of a command on a machine.
//!
//! One side [holds](hold) a local port and the other [dials](dial) the broker. HTTP/2 does the work
//! in between: every connection is one of its streams, with its own flow control. A connection that
//! comes while there is no link waits for the next one, and nothing of it is read until the broker
//! was reached, so that none is ever sent twice.
use bytes::Bytes;
use h2::{Ping, PingPong, RecvStream, SendStream, client::SendRequest};
use std::{future::poll_fn, net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, Interest},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
};

/// What one connection may have on its way.
const WINDOW: u32 = 1 << 20;
const CONNECTIONS: u32 = 1024;
const PART: usize = 32 * 1024;
/// How often the other side is asked whether it is still there, and how long it may take to answer.
/// A computer that wakes up finds out by this that the connection is gone.
const ASK_EVERY: Duration = Duration::from_secs(15);
const ANSWER_LIMIT: Duration = Duration::from_secs(20);
/// How long to wait before the broker is dialed again when nothing answered there.
const PAUSE: Duration = Duration::from_secs(1);

/// The link that connections go through now, if there is one.
pub type Current = Option<Link>;

/// A link, with a number that tells it from earlier ones.
#[derive(Clone)]
pub struct Link {
    number: u64,
    streams: SendRequest<Bytes>,
}

fn failed(error: &h2::Error) -> String {
    format!("the connection ended: {error}")
}

/// Returns when the other side no longer answers.
async fn silence(pings: Option<PingPong>) {
    let Some(mut pings) = pings else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(ASK_EVERY).await;
        let answer = tokio::time::timeout(ANSWER_LIMIT, pings.ping(Ping::opaque())).await;
        if !matches!(answer, Ok(Ok(_))) {
            return;
        }
    }
}

/// Connect everything that comes through `pipe` to `broker`, until the other side is gone.
///
/// # Errors
/// The connection broke, or the other side does not answer.
pub async fn dial<T>(pipe: T, broker: SocketAddr) -> Result<(), String>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let mut connection = h2::server::Builder::new()
        .initial_window_size(WINDOW)
        .initial_connection_window_size(WINDOW * 4)
        .max_concurrent_streams(CONNECTIONS)
        .handshake::<_, Bytes>(pipe)
        .await
        .map_err(|error| failed(&error))?;
    let silence = silence(connection.ping_pong());
    tokio::pin!(silence);
    // They end with the link.
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            stream = connection.accept() => match stream {
                Some(Ok((request, answer))) => {
                    connections.spawn(connect(request.into_body(), answer, broker));
                }
                Some(Err(error)) => return Err(failed(&error)),
                None => return Ok(()),
            },
            Some(_) = connections.join_next() => {}
            () = &mut silence => return Err("the other side does not answer".to_owned()),
        }
    }
}

async fn connect(
    incoming: RecvStream,
    mut answer: h2::server::SendResponse<Bytes>,
    broker: SocketAddr,
) {
    let say = |status| {
        let mut response = http::Response::new(());
        *response.status_mut() = status;
        response
    };
    match TcpStream::connect(broker).await {
        Ok(stream) => {
            if let Ok(outgoing) = answer.send_response(say(http::StatusCode::OK), false) {
                let _ = splice(stream, outgoing, incoming).await;
            }
        }
        // The other side asks again.
        Err(_) => {
            let _ = answer.send_response(say(http::StatusCode::SERVICE_UNAVAILABLE), true);
        }
    }
}

/// Have connections go through `pipe` until it ends. A later link takes the place of this one.
///
/// # Errors
/// The connection broke, or the other side does not answer.
pub async fn offer<T>(pipe: T, current: &watch::Sender<Current>) -> Result<(), String>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let (streams, mut connection) = h2::client::Builder::new()
        .initial_window_size(WINDOW)
        .initial_connection_window_size(WINDOW * 4)
        .handshake::<_, Bytes>(pipe)
        .await
        .map_err(|error| failed(&error))?;
    let silence = silence(connection.ping_pong());
    let mut number = 0;
    current.send_modify(|link| {
        number = link.as_ref().map_or(0, |link| link.number) + 1;
        *link = Some(Link { number, streams });
    });
    let ended = tokio::select! {
        ended = &mut connection => ended.map_err(|error| failed(&error)),
        () = silence => Err("the other side does not answer".to_owned()),
    };
    current.send_if_modified(|link| {
        let own = link.as_ref().is_some_and(|link| link.number == number);
        if own {
            *link = None;
        }
        own
    });
    ended
}

/// Take connections and pass them on through the current link. They wait while there is none.
pub async fn hold(listener: TcpListener, current: watch::Receiver<Current>) {
    loop {
        match listener.accept().await {
            Ok((client, _)) => drop(tokio::spawn(pass_on(client, current.clone()))),
            // Such as too many open files. Others go on, and may end.
            Err(_) => tokio::time::sleep(PAUSE).await,
        }
    }
}

async fn pass_on(client: TcpStream, mut current: watch::Receiver<Current>) {
    let opened = tokio::select! {
        opened = open(&mut current) => opened,
        () = gone(&client) => return,
    };
    if let Some((outgoing, incoming)) = opened {
        let _ = splice(client, outgoing, incoming).await;
    }
}

/// Returns when a client that waits has given up.
async fn gone(client: &TcpStream) {
    loop {
        match client.ready(Interest::READABLE).await {
            Ok(ready) if !ready.is_read_closed() => tokio::time::sleep(PAUSE).await,
            _ => return,
        }
    }
}

/// A stream to the broker, as soon as there is one. Nothing when there will be no link any more.
async fn open(current: &mut watch::Receiver<Current>) -> Option<(SendStream<Bytes>, RecvStream)> {
    loop {
        let link = current.wait_for(Option::is_some).await.ok()?.clone();
        if let Some(link) = link
            && let Some(opened) = ask(link.streams).await
        {
            return Some(opened);
        }
        // The link just ended, or the broker is being started.
        tokio::time::sleep(PAUSE).await;
    }
}

async fn ask(streams: SendRequest<Bytes>) -> Option<(SendStream<Bytes>, RecvStream)> {
    let mut streams = streams.ready().await.ok()?;
    let request = http::Request::post("http://broker/").body(()).ok()?;
    let (answer, outgoing) = streams.send_request(request, false).ok()?;
    let answer = answer.await.ok()?;
    (answer.status() == http::StatusCode::OK).then(|| (outgoing, answer.into_body()))
}

/// Copy in both directions until both are done or one fails. A failure ends both, so that what was
/// cut off does not look complete.
async fn splice(
    stream: TcpStream,
    mut outgoing: SendStream<Bytes>,
    mut incoming: RecvStream,
) -> Result<(), ()> {
    let (mut read, mut write) = stream.into_split();
    let there = async {
        let mut part = vec![0; PART];
        loop {
            let length = read.read(&mut part).await.map_err(drop)?;
            if length == 0 {
                return outgoing.send_data(Bytes::new(), true).map_err(drop);
            }
            let mut rest = Bytes::copy_from_slice(&part[..length]);
            while !rest.is_empty() {
                outgoing.reserve_capacity(rest.len());
                let room = poll_fn(|context| outgoing.poll_capacity(context)).await;
                let room = room.ok_or(())?.map_err(drop)?;
                let now = rest.split_to(room.min(rest.len()));
                outgoing.send_data(now, false).map_err(drop)?;
            }
        }
    };
    let back = async {
        while let Some(part) = incoming.data().await {
            let part = part.map_err(drop)?;
            write.write_all(&part).await.map_err(drop)?;
            let _ = incoming.flow_control().release_capacity(part.len());
        }
        write.shutdown().await.map_err(drop)
    };
    tokio::try_join!(there, back).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    /// A service that answers each connection with what it got, once that ended.
    async fn echo() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = stream.split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                });
            }
        });
        address
    }

    async fn held() -> (SocketAddr, watch::Sender<Current>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let (current, link) = watch::channel(None);
        tokio::spawn(hold(listener, link));
        (address, current)
    }

    fn pipe() -> (DuplexStream, DuplexStream) {
        tokio::io::duplex(4096)
    }

    async fn send(address: SocketAddr, bytes: Vec<u8>) -> Vec<u8> {
        let mut stream = TcpStream::connect(address).await.expect("connect");
        let (mut read, mut write) = stream.split();
        // As an HTTP client, it stays until it has the answer. One that ends has given up.
        let mut answer = vec![0; bytes.len()];
        let (sent, got) = tokio::join!(write.write_all(&bytes), read.read_exact(&mut answer));
        sent.expect("sent");
        got.expect("answer");
        write.shutdown().await.expect("end");
        let mut rest = Vec::new();
        read.read_to_end(&mut rest).await.expect("end");
        assert_eq!(rest, [] as [u8; 0]);
        answer
    }

    #[tokio::test]
    async fn many_connections_share_a_link_and_keep_their_own_bytes() {
        let (address, current) = held().await;
        let (one, other) = pipe();
        let broker = echo().await;
        tokio::spawn(dial(one, broker));
        tokio::spawn(async move { offer(other, &current).await });
        let sent = (0..20_u8).map(|number| {
            let bytes = vec![number; 200_000];
            async move { assert_eq!(send(address, bytes.clone()).await, bytes) }
        });
        futures_util::future::join_all(sent).await;
    }

    #[tokio::test]
    async fn work_waits_for_a_link_and_for_the_broker() {
        let (address, current) = held().await;
        let waiting = tokio::spawn(send(address, b"first".to_vec()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished());

        // A link that ends is followed by another, and a broker that is not up yet is asked again.
        let place = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let broker = place.local_addr().expect("address");
        drop(place);
        for _ in 0..2 {
            let (one, other) = pipe();
            let dialing = tokio::spawn(dial(one, broker));
            let offering = offer(other, &current);
            tokio::pin!(offering);
            let ended = tokio::time::timeout(Duration::from_millis(200), &mut offering).await;
            assert!(ended.is_err());
            assert!(!waiting.is_finished());
            dialing.abort();
            let _ = offering.await;
            assert!(current.borrow().is_none());
        }
        let place = TcpListener::bind(broker).await.expect("the same place");
        tokio::spawn(async move {
            let (mut stream, _) = place.accept().await.expect("connection");
            let (mut read, mut write) = stream.split();
            let _ = tokio::io::copy(&mut read, &mut write).await;
        });
        let (one, other) = pipe();
        tokio::spawn(dial(one, broker));
        tokio::spawn(async move { offer(other, &current).await });
        assert_eq!(waiting.await.expect("answer"), b"first");
    }

    #[tokio::test]
    async fn a_later_link_takes_over_and_an_earlier_one_does_not_end_it() {
        let (address, current) = held().await;
        let current = std::sync::Arc::new(current);
        let broker = echo().await;
        let start = || {
            let (one, other) = pipe();
            let dialing = tokio::spawn(dial(one, broker));
            let current = std::sync::Arc::clone(&current);
            (
                dialing,
                tokio::spawn(async move { offer(other, &current).await }),
            )
        };
        let (first, first_offer) = start();
        assert_eq!(send(address, b"a".to_vec()).await, b"a");
        let (_second, _second_offer) = start();
        tokio::time::sleep(Duration::from_millis(50)).await;
        first.abort();
        let _ = first_offer.await;
        assert!(current.borrow().is_some());
        assert_eq!(send(address, b"b".to_vec()).await, b"b");
    }

    #[tokio::test]
    async fn an_answer_that_is_cut_off_does_not_look_complete() {
        let (address, current) = held().await;
        let place = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let broker = place.local_addr().expect("address");
        let (one, other) = pipe();
        let dialing = tokio::spawn(dial(one, broker));
        tokio::spawn(async move { offer(other, &current).await });
        let mut client = TcpStream::connect(address).await.expect("connect");
        client.write_all(b"question").await.expect("sent");
        let (mut stream, _) = place.accept().await.expect("connection");
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nhalf")
            .await
            .expect("half");
        let mut some = [0; 10];
        client.read_exact(&mut some).await.expect("begins");
        dialing.abort();
        // It ends early, by which any HTTP client sees that something is missing.
        let mut rest = Vec::new();
        let _ = client.read_to_end(&mut rest).await;
        assert!(rest.len() < 100);
    }
}
