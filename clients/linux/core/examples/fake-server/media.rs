//! Keep one second of H.264 in memory. Each client loops it starting at an IDR.
use super::Result;
use bytes::Bytes;
use serde_json::{Value, json};
use std::process::Command;
use voxl_client_core::stream::nal_units;

const TWO: &[u8] =
    include_bytes!("../../../../macos/VoxlKit/Tests/VoxlKitTests/Fixtures/two-stripes.bin");
const ONE: &[u8] =
    include_bytes!("../../../../macos/VoxlKit/Tests/VoxlKitTests/Fixtures/one-stripe.bin");

pub struct Video {
    pub hello: Value,
    pub frames: Vec<Vec<Vec<u8>>>,
}

fn ffmpeg(args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-f", "lavfi"])
        .args(args)
        .arg("pipe:1")
        .output()?;
    if !output.status.success() || output.stdout.is_empty() {
        return Err(format!("ffmpeg failed: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(output.stdout)
}

pub fn audio() -> Result<Bytes> {
    // A quiet test tone. One raw 20 ms Opus packet, without an Ogg wrapper.
    let mut packet = vec![2];
    packet.extend(ffmpeg(&[
        "-i",
        "sine=frequency=400:sample_rate=48000",
        "-map",
        "0:a",
        "-af",
        "volume=0.1",
        "-ac",
        "2",
        "-frames:a",
        "1",
        "-c:a",
        "libopus",
        "-f",
        "data",
    ])?);
    Ok(packet.into())
}

fn recording(mut data: &'static [u8]) -> impl Iterator<Item = &'static [u8]> {
    std::iter::from_fn(move || {
        let size = u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize;
        let packet = data.get(4..4 + size)?;
        data = data.get(4 + size..)?;
        Some(packet)
    })
}

pub fn cursor() -> Bytes {
    Bytes::from_static(&TWO[4..4 + 1038])
}

pub fn video(size: (u16, u16), count: u8, fps: usize, fixture: bool) -> Result<Video> {
    let (w, h) = size;
    if !(1..=16).contains(&count) || w % 2 != 0 || h % 2 != 0 || w < 32 || h < 16 * u16::from(count)
    {
        return Err("use even dimensions and 1-16 stripes at least 32x16".into());
    }
    // Match src/video.rs::stripe_layout, including its short final band.
    let step = u32::from(h).div_ceil(u32::from(count)).next_multiple_of(16);
    let stripes: Vec<_> = (0..h)
        .step_by(step as usize)
        .map(|y| (y, u32::from(h - y).min(step) as u16))
        .collect();
    let count = stripes.len() as u8;
    let hello = json!({"t":"hello", "w":w, "h":h, "stripes":stripes, "os":"linux", "mic":true,
        "files":{"upload":true, "download":true, "dir":"Uploads", "drop":false}});
    let mut frames: Vec<Vec<Vec<u8>>> = Vec::new();
    if fixture {
        if size != (640, 480) || count > 2 {
            return Err("fixtures require 640x480 and one or two stripes".into());
        }
        for packet in recording(if count == 1 { ONE } else { TWO }).filter(|p| p[0] == 1) {
            if packet[10] == 0 {
                frames.push(Vec::new());
            }
            frames
                .last_mut()
                .ok_or("missing first stripe")?
                .push(packet.to_vec());
        }
    } else {
        frames.resize_with(fps, Vec::new);
        for (i, &(y, height)) in stripes.iter().enumerate() {
            let stream = ffmpeg(&[
                "-i",
                &format!("testsrc2=size={w}x{height}:rate={fps}"),
                "-vf",
                &format!("hue=h={}", i * 40),
                "-frames:v",
                &fps.to_string(),
                "-c:v",
                "libx264",
                "-threads",
                "2",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-x264-params",
                "aud=1:scenecut=0",
                "-f",
                "h264",
            ])?;
            // Access unit delimiters, including when an encoder slices one frame.
            let mut dest = frames.iter_mut();
            let mut current = None;
            for unit in nal_units(&stream) {
                if unit[0] & 31 == 9 {
                    let frame = dest.next().ok_or("too many access units")?;
                    let mut header = vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, i as u8, count, count, 0];
                    header.extend(y.to_be_bytes());
                    frame.push(header);
                    current = frame.last_mut();
                }
                let packet = current
                    .as_deref_mut()
                    .ok_or("missing access unit delimiter")?;
                if unit[0] & 31 == 5 {
                    packet[1] = 1;
                }
                packet.extend([0, 0, 0, 1]);
                packet.extend(unit);
            }
            if dest.next().is_some() {
                return Err("incomplete video".into());
            }
        }
    }
    Ok(Video { hello, frames })
}
