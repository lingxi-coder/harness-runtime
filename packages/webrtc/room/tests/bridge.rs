use lingxi_webrtc_room::*;
use opus::{Application, Channels, Decoder, Encoder};
use std::f64::consts::TAU;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

fn tone(hz: u32) -> Frame {
    std::array::from_fn(|i| (3000.0 * (TAU * i as f64 * hz as f64 / RATE as f64).sin()) as i16)
}

fn level(frame: &Frame, hz: u32) -> f64 {
    let (mut x, mut y) = (0., 0.);
    for (i, &sample) in frame.iter().enumerate() {
        let phase = TAU * i as f64 * hz as f64 / RATE as f64;
        x += phase.cos() * f64::from(sample);
        y += phase.sin() * f64::from(sample);
    }
    x.hypot(y) * 2. / SAMPLES as f64
}

fn socket() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    s
}

// A loopback forwarder deliberately has no access to room membership.
// This exercises datagrams, not ICE, TURN authentication or SRTP.
fn hop(from: &UdpSocket, to: &UdpSocket, packet: &[u8]) -> Vec<u8> {
    from.send_to(packet, to.local_addr().unwrap()).unwrap();
    let mut buf = [0; MAX_PACKET];
    let (n, sender) = to.recv_from(&mut buf).unwrap();
    assert_eq!(sender, from.local_addr().unwrap());
    buf[..n].to_vec()
}

fn simulate(base: u32, other: u32, relay: bool) {
    let (peer, bridge, forwarder) = (socket(), socket(), socket());
    let route = |from: &UdpSocket, to: &UdpSocket, packet: &[u8]| {
        if relay {
            hop(&forwarder, to, &hop(from, &forwarder, packet))
        } else {
            hop(from, to, packet)
        }
    };
    let mut room = Room::default();
    let ids = [
        room.join().unwrap(),
        room.join().unwrap(),
        room.join().unwrap(),
    ];
    let mut encoders = ids.map(|_| Encoder::new(RATE, Channels::Mono, Application::Voip).unwrap());
    let mut decoders = ids.map(|_| Decoder::new(RATE, Channels::Mono).unwrap());
    let people = [base, base + 200, base + 400];
    let bots = [base + 600, base + 800];
    let mut floor = room.start_speech();
    let mut elapsed = Vec::new();
    for tick in 0..90 {
        let start = Instant::now();
        let window = room.input_window();
        for (i, id) in ids.iter().enumerate() {
            let packet = encoders[i]
                .encode_vec(&tone(people[i]), MAX_PACKET)
                .unwrap();
            room.receive(*id, window, &route(&peer, &bridge, &packet))
                .unwrap();
        }
        if tick == 30 {
            floor = room.start_speech();
        }
        if tick <= 60 {
            room.speech(floor, window, &tone(bots[usize::from(tick >= 30)]))
                .unwrap();
        }
        if tick == 60 {
            room.interrupt();
            assert_eq!(
                room.speech(floor, window, &tone(bots[1])),
                Err(Error::StaleFrame)
            );
        }
        let mut received = [0; 3];
        room.render(|id, packet| {
            let index = ids.iter().position(|&k| k == id).unwrap();
            received[index] += 1;
            let mut frame = [0; SAMPLES];
            let packet = route(&bridge, &peer, packet);
            assert_eq!(
                decoders[index].decode(&packet, &mut frame, false).unwrap(),
                SAMPLES
            );
            if tick % 30 >= 15 {
                for (i, hz) in people.iter().enumerate() {
                    let amp = level(&frame, *hz);
                    if i == index {
                        assert!(amp < 400., "self {amp}");
                    } else {
                        assert!(amp > 700., "missing {amp}");
                    }
                }
                for (i, hz) in bots.iter().enumerate() {
                    let amp = level(&frame, *hz);
                    if tick / 30 == i as u64 {
                        assert!(amp > 700., "bot missing {amp}");
                    } else {
                        assert!(amp < 400., "unexpected bot {amp}");
                    }
                }
                assert!(level(&frame, other) < 400.);
            }
        })
        .unwrap();
        assert_eq!(received, [1; 3]);
        elapsed.push(start.elapsed());
    }
    elapsed.sort();
    eprintln!(
        "relay={relay} markers={people:?}/{bots:?} p95 incl. test codecs & checks {:?}",
        elapsed[85]
    );
}

#[test]
fn independent_rooms_over_direct_and_relayed_loopback() {
    std::thread::scope(|s| {
        s.spawn(|| simulate(400, 1600, false));
        s.spawn(|| simulate(1600, 400, true));
    });
}

#[test]
fn stale_missing_and_invalid_uplinks() {
    let mut room = Room::default();
    let mut other = Room::default();
    let old = room.join().unwrap();
    let window = room.input_window();
    assert_eq!(other.receive(old, window, &[1]), Err(Error::UnknownStream));
    assert_eq!(room.receive(old, window, &[]), Err(Error::InvalidOpus));
    assert_eq!(
        room.receive(old, window, &[0; MAX_PACKET + 1]),
        Err(Error::InvalidOpus)
    );
    room.mute(old, true).unwrap();
    assert_eq!(room.receive(old, window, &[1]), Err(Error::StaleFrame));
    room.mute(old, false).unwrap();
    assert_eq!(room.receive(old, window, &[1]), Err(Error::StaleFrame));
    let prior = room.input_window();
    let guest = room.join().unwrap();
    assert_eq!(room.receive(old, prior, &[1]), Err(Error::StaleFrame));
    room.leave(guest).unwrap();
    let window = room.input_window();
    let mut packets = 0;
    room.render(|_, _| packets += 1).unwrap();
    assert_eq!(packets, 1);
    assert_eq!(room.receive(old, window, &[1]), Err(Error::StaleFrame));
    let token = room.start_speech();
    room.leave(old).unwrap();
    let new = room.join().unwrap();
    assert_ne!(old, new);
    assert_eq!(room.receive(old, window, &[1]), Err(Error::UnknownStream));
    assert_eq!(
        room.speech(token, room.input_window(), &[1; SAMPLES]),
        Err(Error::StaleFrame)
    );
}

#[test]
fn interrupted_speech_cannot_bleed_into_the_next_opus_packet() {
    let mut room = Room::default();
    room.join().unwrap();
    let mut silent = Vec::new();
    room.render(|_, data| silent.extend_from_slice(data))
        .unwrap();
    let token = room.start_speech();
    for _ in 0..5 {
        room.speech(token, room.input_window(), &tone(800)).unwrap();
        room.render(|_, _| {}).unwrap();
    }
    room.interrupt();
    room.render(|_, data| assert!(data == silent, "stopped speech left encoder history"))
        .unwrap();
}
