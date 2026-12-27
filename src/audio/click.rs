//! The key clicks that say a recording has started, stopped or gone wrong.

use crate::audio::microphone::Com;
use std::f32::consts::PI;
use std::ptr;
use std::sync::mpsc::{self, Sender};
use std::thread;
use windows::core::Result;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};

const RATE: u32 = 48_000;

#[derive(Debug, Clone, Copy)]
pub enum Click {
    Start,
    Stop,
    Cancel,
    Error,
}

enum Order {
    GetReady,
    Play(Click, f32),
    Rest,
}

/// Plays the click of a real key, quietly and in the background. A click tells you as much as a
/// chime but never gets tiring, however often the pill comes up.
///
/// It has to come with the key that moves, but opening the speakers takes a tenth of a second.
/// So they are opened ahead, and they run without a sound while the pill is up.
pub struct Clicks(Sender<Order>);

impl Clicks {
    pub fn new() -> Self {
        let (orders, ordered) = mpsc::channel();
        thread::spawn(move || {
            let _com = Com::start();
            let mut speakers = Speakers::open().ok();
            for order in ordered {
                match order {
                    Order::GetReady => {
                        if !speakers.as_ref().is_some_and(Speakers::are_in_use) {
                            speakers = Speakers::open().ok();
                        }
                        if let Some(speakers) = &speakers {
                            speakers.run();
                        }
                    }
                    Order::Play(click, volume) => {
                        let sound = synthesize(click, volume);
                        let play = |speakers: &Speakers| speakers.play(&sound).is_ok();
                        if !speakers.as_ref().is_some_and(play) {
                            // Unplugged since they were opened, most likely.
                            speakers = Speakers::open().ok().filter(play);
                        }
                    }
                    Order::Rest => {
                        if let Some(speakers) = &speakers {
                            speakers.rest();
                        }
                    }
                }
            }
        });
        Self(orders)
    }

    /// There will be something to play in a moment.
    pub fn get_ready(&self) {
        let _ = self.0.send(Order::GetReady);
    }

    pub fn play(&self, click: Click, volume: f32) {
        let _ = self.0.send(Order::Play(click, volume.clamp(0.0, 1.0)));
    }

    /// That was all for now, so the speakers may go to sleep.
    pub fn rest(&self) {
        let _ = self.0.send(Order::Rest);
    }
}

/// The speakers or headphones Windows used when they were opened.
struct Speakers {
    name: String,
    client: IAudioClient,
    sound: IAudioRenderClient,
}

impl Speakers {
    fn open() -> Result<Self> {
        /// More than all clicks together take, in units of 100 nanoseconds.
        const BUFFER: i64 = 5_000_000;
        const FLOAT: u16 = 3;
        const FORMAT: WAVEFORMATEX = WAVEFORMATEX {
            wFormatTag: FLOAT,
            nChannels: 1,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 32,
            cbSize: 0,
        };

        let device = device_in_use()?;
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER,
                0,
                &FORMAT,
                None,
            )?;
            let sound = client.GetService()?;
            Ok(Self { name: name_of(&device)?, client, sound })
        }
    }

    /// Whether Windows would still pick these.
    fn are_in_use(&self) -> bool {
        device_in_use().and_then(|device| name_of(&device)).is_ok_and(|name| name == self.name)
    }

    /// With nothing to play they are silent, and whatever comes in is played right away.
    fn run(&self) {
        unsafe {
            let _ = self.client.Reset();
            let _ = self.client.Start();
        }
    }

    fn play(&self, samples: &[f32]) -> Result<()> {
        let length = samples.len() as u32;
        unsafe {
            let buffer = self.sound.GetBuffer(length)?;
            ptr::copy_nonoverlapping(samples.as_ptr(), buffer.cast(), samples.len());
            self.sound.ReleaseBuffer(length, 0)?;
            // Fails if they are running already, which is just as well.
            let _ = self.client.Start();
        }
        Ok(())
    }

    fn rest(&self) {
        let _ = unsafe { self.client.Stop() };
    }
}

fn device_in_use() -> Result<IMMDevice> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        devices.GetDefaultAudioEndpoint(eRender, eConsole)
    }
}

fn name_of(device: &IMMDevice) -> Result<String> {
    unsafe {
        let name = device.GetId()?;
        let text = name.to_string().unwrap_or_default();
        CoTaskMemFree(Some(name.as_ptr().cast()));
        Ok(text)
    }
}

fn synthesize(click: Click, volume: f32) -> Vec<f32> {
    const LENGTH_S: f32 = 0.05;

    // (delay in seconds, pitch in Hz, loudness): the key coming out is a bright tick, going
    // in a deeper tock. An error knocks twice.
    let clicks: &[(f32, f32, f32)] = match click {
        Click::Start => &[(0.0, 1_350.0, 0.8)],
        Click::Stop => &[(0.0, 880.0, 1.0)],
        Click::Cancel => &[(0.0, 620.0, 0.7)],
        Click::Error => &[(0.0, 420.0, 0.9), (0.11, 340.0, 0.9)],
    };

    let end = clicks.last().map_or(0.0, |click| click.0) + LENGTH_S;
    let mut samples = vec![0.0f32; (end * RATE as f32) as usize];
    for &(delay, pitch, loudness) in clicks {
        let start = (delay * RATE as f32) as usize;
        let mut noise = 0x2545_F491u32;
        for (i, slot) in samples[start..].iter_mut().enumerate() {
            let t = i as f32 / RATE as f32;
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            // The snap of the contact, the ring of the cap, and the thud of the housing.
            let snap = (noise as f32 / u32::MAX as f32 * 2.0 - 1.0) * 0.30 * (-t / 0.0008).exp();
            let cap = (2.0 * PI * pitch * t).sin() * 0.55 * (-t / 0.0045).exp();
            let housing = (2.0 * PI * 190.0 * t).sin() * 0.45 * (-t / 0.0100).exp();
            // A millisecond of fade-in keeps the edge crisp without a harsh pop.
            let attack = (t / 0.001).min(1.0);
            *slot += (snap + cap + housing) * attack * loudness * volume * 0.8;
        }
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Click; 4] = [Click::Start, Click::Stop, Click::Cancel, Click::Error];

    fn peak(click: Click, volume: f32) -> f32 {
        synthesize(click, volume).iter().fold(0.0, |most, sample| sample.abs().max(most))
    }

    #[test]
    fn clicks_are_short_and_end_in_silence() {
        for click in ALL {
            let samples = synthesize(click, 1.0);
            let mean = samples.iter().sum::<f32>() / samples.len() as f32;
            assert!(mean.abs() < 0.01, "{click:?} has a DC offset of {mean}");
            assert!(samples.len() <= 48 * 165, "{click:?} is too long");
            assert!(samples[samples.len() - 48..].iter().all(|sample| sample.abs() < 0.01), "{click:?} is cut off");
        }
    }

    #[test]
    fn clicks_can_be_heard_but_never_distort() {
        for click in ALL {
            assert!((0.1..0.3).contains(&peak(click, 0.35)), "{}", peak(click, 0.35));
            assert!(peak(click, 1.0) < 0.9, "{}", peak(click, 1.0));
        }
    }
}
