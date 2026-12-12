use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use fix_codec::{Decoder, Message, UtcMillis, frame};
use fix_session::{Config, Disposition, Elapsed, Now, Role, SequenceNumbers, Session};
use hdrhistogram::Histogram;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const BUFFER_MAX: usize = 16 * 1024 * 1024;
const ORDERS_MAX: usize = 1_000_000;

fn invalid(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text)
}

fn now(start: Instant) -> Now {
    Now {
        utc: UtcMillis(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        ),
        elapsed: Elapsed(start.elapsed().as_millis() as u64),
    }
}

fn socket(address: &str) -> Result<SocketAddr> {
    let address: SocketAddr = address.parse()?;
    if !address.ip().is_loopback() {
        return Err(invalid("The benchmark adapter requires loopback addresses").into());
    }
    Ok(address)
}

fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(body.len() + 3);
    bytes.extend_from_slice(&((body.len() + 3) as u16).to_le_bytes());
    bytes.push(kind);
    bytes.extend_from_slice(body);
    bytes
}

fn number(bytes: &[u8], offset: usize, len: usize) -> Result<u64> {
    let part = bytes
        .get(offset..offset + len)
        .ok_or_else(|| invalid("Short MEX frame"))?;
    let mut value = [0; 8];
    value[..len].copy_from_slice(part);
    Ok(u64::from_le_bytes(value))
}

#[derive(Debug)]
struct Order {
    clid: Vec<u8>,
    side: Vec<u8>,
    symbol: Vec<u8>,
    quantity: u64,
    price: u64,
    exchange_id: u64,
    filled: u64,
    value: u64,
    sent: Instant,
    acked: bool,
    pending_fill: Option<Vec<u8>>,
}

fn new_order(message: &Message<'_>, id: u64) -> Result<(Order, Vec<u8>)> {
    let fields = message.fields();
    if message.msg_type() != b"D" || fields.get(40) != Some(b"2") || fields.get(59) != Some(b"1") {
        return Err(invalid("Only GTC limit NewOrderSingle is supported").into());
    }
    let symbol = fields
        .get_u64(55)
        .filter(|v| *v > 0 && u32::try_from(*v).is_ok())
        .ok_or_else(|| invalid("Symbol must be a positive u32 MEX symbol ID"))?;
    let quantity = fields
        .get_u64(38)
        .filter(|v| *v == 1)
        .ok_or_else(|| invalid("The benchmark requires one unit per order"))?;
    let price = fields
        .get(44)
        .and_then(|v| std::str::from_utf8(v).ok())
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0 && v.fract() == 0.0 && *v < i64::MAX as f64)
        .ok_or_else(|| invalid("Price must be a positive integer tick value"))?
        as u64;
    let side = fields
        .get(54)
        .filter(|v| *v == b"1" || *v == b"2")
        .ok_or_else(|| invalid("Invalid Side"))?;
    let clid = fields
        .get(11)
        .filter(|v| !v.is_empty() && v.len() <= 128)
        .ok_or_else(|| invalid("Invalid ClOrdID"))?;
    let mut body = Vec::with_capacity(34);
    body.extend_from_slice(&id.to_le_bytes());
    body.extend_from_slice(&id.to_le_bytes());
    body.extend_from_slice(&(symbol as u32).to_le_bytes());
    body.push(u8::from(side == b"2"));
    body.push(0);
    body.extend_from_slice(&price.to_le_bytes());
    body.extend_from_slice(&(quantity as u32).to_le_bytes());
    Ok((
        Order {
            clid: clid.to_vec(),
            side: side.to_vec(),
            symbol: fields.get(55).unwrap_or_default().to_vec(),
            quantity,
            price,
            exchange_id: 0,
            filled: 0,
            value: 0,
            sent: Instant::now(),
            acked: false,
            pending_fill: None,
        },
        packet(2, &body),
    ))
}

fn read_available(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<bool> {
    let mut bytes = [0; 65536];
    match stream.read(&mut bytes) {
        Ok(0) => Ok(false),
        Ok(count) => {
            if buf.len() + count > BUFFER_MAX {
                return Err(invalid("Read buffer limit reached").into());
            }
            buf.extend_from_slice(&bytes[..count]);
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(true),
        Err(error) => Err(error.into()),
    }
}

fn flush(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    match stream.write(buf) {
        Ok(0) => Err(invalid("Zero-length TCP write").into()),
        Ok(count) => {
            buf.drain(..count);
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Err(error) => Err(error.into()),
    }
}

struct Bridge {
    session: Session,
    start: Instant,
    orders: HashMap<u64, Order>,
    requests: u64,
    acks: u64,
    fills: u64,
    rejects: u64,
    sequence: u64,
    rtt: Histogram<u64>,
    completed: bool,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = writeln!(
            io::stdout(),
            "{}",
            serde_json::json!({
                "completed": self.completed,
                "requests": self.requests, "acks": self.acks, "fill_reports": self.fills,
                "rejects": self.rejects, "resting_orders": self.orders.len(), "mex_sequence": self.sequence,
                "mex_rtt_including_adapter_queue_us": {
                    "count": self.rtt.len(), "p50": self.rtt.value_at_quantile(0.5),
                    "p99": self.rtt.value_at_quantile(0.99), "max": self.rtt.max()
                }
            })
        );
    }
}

impl Bridge {
    fn report(&mut self, bytes: &[u8]) -> Result<()> {
        let kind = bytes[2];
        let expected_len = match kind {
            66 => 35,
            67 | 73 => 24,
            68 => 48,
            _ => 0,
        };
        if bytes.len() != expected_len {
            return Err(invalid("Unexpected MEX report type or size").into());
        }
        let seq = number(bytes, 3, 8)?;
        if seq != self.sequence + 1 {
            return Err(invalid("MEX report sequence gap").into());
        }
        self.sequence = seq;
        self.translate(bytes)
    }

    fn translate(&mut self, bytes: &[u8]) -> Result<()> {
        let kind = bytes[2];
        let seq = number(bytes, 3, 8)?;
        let id = number(bytes, if kind == 68 { 19 } else { 11 }, 8)?;
        let order = self
            .orders
            .get_mut(&id)
            .ok_or_else(|| invalid(&format!("Unknown MEX order ID {id}; frame {bytes:?}")))?;
        if kind == 68 && !order.acked {
            if order.pending_fill.is_some() {
                return Err(invalid("Only one fill before Ack is supported").into());
            }
            order.pending_fill = Some(bytes.to_vec());
            return Ok(());
        }
        let (exec_type, status, leaves, last_qty, last_price, reason) = match kind {
            66 => {
                if order.acked {
                    return Err(invalid("Duplicate MEX Ack").into());
                }
                order.acked = true;
                self.acks += 1;
                self.rtt
                    .record((order.sent.elapsed().as_micros() as u64).max(1))?;
                order.exchange_id = number(bytes, 23, 8)?;
                (
                    b"0".as_slice(),
                    b"0".as_slice(),
                    number(bytes, 31, 4)?
                        + order
                            .pending_fill
                            .as_ref()
                            .map(|fill| number(fill, 39, 4))
                            .transpose()?
                            .unwrap_or(0),
                    0,
                    0,
                    None,
                )
            }
            68 => {
                self.fills += 1;
                order.exchange_id = number(bytes, 11, 8)?;
                let price = number(bytes, 31, 8)?;
                let quantity = number(bytes, 39, 4)?;
                let leaves = number(bytes, 43, 4)?;
                order.filled += quantity;
                order.value = order
                    .value
                    .checked_add(
                        price
                            .checked_mul(quantity)
                            .ok_or_else(|| invalid("Trade value overflow"))?,
                    )
                    .ok_or_else(|| invalid("Trade value overflow"))?;
                if order.filled + leaves != order.quantity {
                    return Err(invalid("MEX fill quantity mismatch").into());
                }
                (
                    b"F".as_slice(),
                    if leaves == 0 {
                        b"2".as_slice()
                    } else {
                        b"1".as_slice()
                    },
                    leaves,
                    quantity,
                    price,
                    None,
                )
            }
            67 => {
                self.rejects += 1;
                (b"8".as_slice(), b"8".as_slice(), 0, 0, 0, Some(bytes[23]))
            }
            _ => return Err(invalid("MEX Done is outside the GTC limit workload").into()),
        };
        let stamp = now(self.start);
        self.session
            .send_app(stamp, b"8", |body| {
                body.field_u64(37, order.exchange_id)
                    .field_u64(17, seq)
                    .field(11, &order.clid)
                    .field(150, exec_type)
                    .field(39, status)
                    .field(55, &order.symbol)
                    .field(54, &order.side)
                    .field_u64(38, order.quantity)
                    .field(40, b"2")
                    .field_u64(44, order.price)
                    .field(59, b"1")
                    .field_u64(151, leaves)
                    .field_u64(14, order.filled)
                    .field_u64(6, order.value.checked_div(order.filled).unwrap_or(0));
                if last_qty > 0 {
                    body.field_u64(32, last_qty).field_u64(31, last_price);
                }
                if let Some(code) = reason {
                    body.field(58, format!("MEX reason {code}").as_bytes());
                }
            })
            .map_err(|error| invalid(&format!("FIX report send failed: {error:?}")))?;
        let pending = order.pending_fill.take();
        if status == b"2" || status == b"8" {
            self.orders.remove(&id);
        }
        if let Some(fill) = pending {
            self.translate(&fill)?;
        }
        Ok(())
    }
}

fn run(listen: &str, mex_address: &str) -> Result<()> {
    let listener = TcpListener::bind(socket(listen)?)?;
    println!("Listening {}", listener.local_addr()?);
    io::stdout().flush()?;
    let (mut client, _) = listener.accept()?;
    client.set_nodelay(true)?;
    let mut mex = TcpStream::connect(socket(mex_address)?)?;
    mex.set_nodelay(true)?;
    mex.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let mut credentials = [0; 32];
    credentials[..5].copy_from_slice(b"bench");
    credentials[16..21].copy_from_slice(b"bench");
    mex.write_all(&packet(1, &credentials))?;
    let mut reply = [0; 11];
    mex.read_exact(&mut reply)?;
    if reply[..3] != [11, 0, 64] || number(&reply, 3, 8)? != 1 {
        return Err(invalid("MEX Logon failed").into());
    }
    client.set_nonblocking(true)?;
    mex.set_nonblocking(true)?;
    let start = Instant::now();
    let mut session = Session::new(
        Config::new(Role::Acceptor, b"FIX.4.4", b"MEX", b"BENCH"),
        SequenceNumbers::default(),
    );
    session.on_connected(now(start));
    let mut bridge = Bridge {
        session,
        start,
        orders: HashMap::new(),
        requests: 0,
        acks: 0,
        fills: 0,
        rejects: 0,
        sequence: 1,
        rtt: Histogram::new(3)?,
        completed: false,
    };
    let (mut fix_in, mut fix_out, mut mex_in, mut mex_out) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut decoder = Decoder::new(256);
    loop {
        if !read_available(&mut client, &mut fix_in)? {
            break;
        }
        let mut used = 0;
        while let Some(len) =
            frame(&fix_in[used..], 16 * 1024).map_err(|e| invalid(&format!("FIX frame: {e:?}")))?
        {
            let message = decoder
                .decode(&fix_in[used..used + len])
                .map_err(|e| invalid(&format!("FIX decode: {e:?}")))?;
            let disposition = bridge.session.on_message(now(start), &message);
            if disposition == Disposition::Deliver {
                if bridge.orders.len() >= ORDERS_MAX {
                    return Err(invalid("Live order limit reached").into());
                }
                bridge.requests += 1;
                let (order, bytes) = new_order(&message, bridge.requests)?;
                bridge.orders.insert(bridge.requests, order);
                mex_out.extend_from_slice(&bytes);
            }
            used += len;
        }
        fix_in.drain(..used);
        if !read_available(&mut mex, &mut mex_in)? {
            return Err(invalid("MEX disconnected").into());
        }
        let mut used = 0;
        while mex_in.len() - used >= 3 {
            let len = usize::from(u16::from_le_bytes([mex_in[used], mex_in[used + 1]]));
            if !(11..=64).contains(&len) {
                return Err(invalid("Invalid MEX frame length").into());
            }
            if mex_in.len() - used < len {
                break;
            }
            bridge.report(&mex_in[used..used + len])?;
            bridge.session.take_output(&mut fix_out);
            used += len;
        }
        mex_in.drain(..used);
        bridge.session.on_timer(now(start));
        bridge.session.take_output(&mut fix_out);
        bridge.session.take_events().for_each(drop);
        if mex_out.len() > BUFFER_MAX || fix_out.len() > BUFFER_MAX {
            return Err(invalid("Write buffer limit reached").into());
        }
        flush(&mut mex, &mut mex_out)?;
        flush(&mut client, &mut fix_out)?;
        if bridge.session.disconnect_requested() && fix_out.is_empty() {
            break;
        }
        std::hint::spin_loop();
    }
    bridge.completed = true;
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        return Err(invalid("Usage: mex-benchmark-adapter LISTEN_IP:PORT MEX_IP:PORT").into());
    }
    run(&args[1], &args[2])
}

#[cfg(test)]
mod tests {
    use super::*;
    use fix_session::State;

    fn fixture(hex: &str) -> Vec<u8> {
        hex.split_whitespace()
            .map(|v| u8::from_str_radix(v, 16).unwrap())
            .collect()
    }

    fn bridge() -> Bridge {
        let start = Instant::now();
        let mut session = Session::new(
            Config::new(Role::Acceptor, b"FIX.4.4", b"MEX", b"BENCH"),
            SequenceNumbers::default(),
        );
        let mut peer = Session::new(
            Config::new(Role::Initiator, b"FIX.4.4", b"BENCH", b"MEX"),
            SequenceNumbers::default(),
        );
        session.on_connected(now(start));
        peer.on_connected(now(start));
        let mut bytes = Vec::new();
        peer.take_output(&mut bytes);
        let mut decoder = Decoder::new(256);
        session.on_message(now(start), &decoder.decode(&bytes).unwrap());
        assert_eq!(session.state(), State::Active);
        bytes.clear();
        session.take_output(&mut bytes);
        Bridge {
            session,
            start,
            orders: HashMap::new(),
            requests: 0,
            acks: 0,
            fills: 0,
            rejects: 0,
            sequence: 1,
            rtt: Histogram::new(3).unwrap(),
            completed: false,
        }
    }

    #[test]
    fn trade_before_ack_waits_for_real_ack_and_preserves_quantities() {
        let mut bridge = bridge();
        bridge.orders.insert(
            7,
            Order {
                clid: b"client-order-7".to_vec(),
                side: b"1".to_vec(),
                symbol: b"1".to_vec(),
                quantity: 1,
                price: 100,
                exchange_id: 0,
                filled: 0,
                value: 0,
                sent: Instant::now(),
                acked: false,
                pending_fill: None,
            },
        );
        let fill = fixture(
            "30 00 44 02 00 00 00 00 00 00 00 09 00 00 00 00 00 00 00 07 00 00 00 00 00 00 00 01 00 00 00 64 00 00 00 00 00 00 00 01 00 00 00 00 00 00 00 01",
        );
        bridge.report(&fill).unwrap();
        let mut output = Vec::new();
        bridge.session.take_output(&mut output);
        assert!(
            output.is_empty(),
            "A trade must not create an acknowledgement"
        );
        let ack = fixture(
            "23 00 42 03 00 00 00 00 00 00 00 07 00 00 00 00 00 00 00 01 00 00 00 09 00 00 00 00 00 00 00 00 00 00 00",
        );
        bridge.report(&ack).unwrap();
        bridge.session.take_output(&mut output);
        let mut decoder = Decoder::new(256);
        let len = frame(&output, 16384).unwrap().unwrap();
        let message = decoder.decode(&output[..len]).unwrap();
        assert_eq!(message.fields().get(150), Some(b"0".as_slice()));
        assert_eq!(message.fields().get(11), Some(b"client-order-7".as_slice()));
        assert_eq!(message.fields().get_u64(14), Some(0));
        assert_eq!(message.fields().get_u64(151), Some(1));
        let message = decoder.decode(&output[len..]).unwrap();
        assert_eq!(message.fields().get(150), Some(b"F".as_slice()));
        assert_eq!(message.fields().get(39), Some(b"2".as_slice()));
        assert_eq!(message.fields().get_u64(14), Some(1));
        assert_eq!(message.fields().get_u64(151), Some(0));
        assert_eq!(message.fields().get_u64(31), Some(100));
        assert_eq!(bridge.acks, 1);
        assert_eq!(bridge.fills, 1);
        assert!(bridge.orders.is_empty());
    }

    #[test]
    fn report_sequence_gap_is_an_error() {
        let mut bridge = bridge();
        let ack = fixture(
            "23 00 42 03 00 00 00 00 00 00 00 07 00 00 00 00 00 00 00 01 00 00 00 09 00 00 00 00 00 00 00 01 00 00 00",
        );
        assert!(
            bridge
                .report(&ack)
                .unwrap_err()
                .to_string()
                .contains("sequence gap")
        );
    }
}
