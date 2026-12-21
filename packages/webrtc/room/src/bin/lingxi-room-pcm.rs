//! Private binary pipe to the room owner process. It never opens a network
//! listener. Each request is a count, one PCM16 frame per human and the floor.
//! Replies are exactly one mix-minus PCM16 frame per human in the same order.
#![forbid(unsafe_code)]
use lingxi_webrtc_room::{MAX_MEMBERS, SAMPLES, mix_pcm};
use std::io::{self, Read, Write};

fn main() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::BufWriter::new(io::stdout().lock());
    let mut count = [0_u8];
    let mut packet = [0_u8; SAMPLES * 2];
    let mut frames = vec![[0_i16; SAMPLES]; MAX_MEMBERS + 1];
    while input.read(&mut count)? != 0 {
        let n = usize::from(count[0]);
        if !(1..=MAX_MEMBERS).contains(&n) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        for frame in &mut frames[..=n] {
            input.read_exact(&mut packet)?;
            for (sample, pair) in frame.iter_mut().zip(packet.as_chunks::<2>().0) {
                *sample = i16::from_le_bytes(*pair);
            }
        }
        let (people, bot) = frames.split_at_mut(n);
        mix_pcm(people, &bot[0]).map_err(|_| io::ErrorKind::InvalidInput)?;
        for frame in people {
            for (sample, pair) in frame.iter().zip(packet.as_chunks_mut::<2>().0) {
                *pair = sample.to_le_bytes();
            }
            output.write_all(&packet)?;
            frame.fill(0);
        }
        output.flush()?;
        bot[0].fill(0);
        packet.fill(0);
    }
    Ok(())
}
