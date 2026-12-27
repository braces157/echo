//! Writes model files the way the engine reads them (GGUF): settings, a list of tables, and then
//! the numbers in them.

use crate::add_model::weights::{Adapter, Tensor};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::windows::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

/// Every table starts at a multiple of this.
const STEP: u64 = 32;
/// Numbers that share one scale when they are stored as bytes.
const BLOCK: usize = 32;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Count(u32),
    Real(f32),
    Flag(bool),
    Text(String),
    Texts(Vec<String>),
    Numbers(Vec<i32>),
}

/// How a table is stored: as it is, at half the size, or at about a quarter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    Whole,
    Half,
    Bytes,
}

impl Stored {
    fn size(self, numbers: usize) -> usize {
        match self {
            Self::Whole => numbers * 4,
            Self::Half => numbers * 2,
            Self::Bytes => numbers / BLOCK * (BLOCK + 2),
        }
    }

    fn encode(self, numbers: &[f32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.size(numbers.len()));
        match self {
            Self::Whole => bytes.extend(numbers.iter().flat_map(|number| number.to_le_bytes())),
            Self::Half => bytes.extend(numbers.iter().flat_map(|&number| to_half(number).to_le_bytes())),
            Self::Bytes => {
                for block in numbers.chunks_exact(BLOCK) {
                    let scale = block.iter().fold(0.0f32, |most, number| most.max(number.abs())) / 127.0;
                    let inverse = if scale == 0.0 { 0.0 } else { 1.0 / scale };
                    bytes.extend(to_half(scale).to_le_bytes());
                    bytes.extend(block.iter().map(|number| (number * inverse).round() as i8 as u8));
                }
            }
        }
        bytes
    }
}

/// The nearest number with half as many digits. Exactly in between, the even one is taken.
fn to_half(number: f32) -> u16 {
    let bits = number.to_bits();
    let (sign, size) = ((bits >> 16) as u16 & 0x8000, bits & 0x7FFF_FFFF);
    let half = if size > 0x7F80_0000 {
        0x7E00 // Not a number
    } else if size >= 0x477F_F000 {
        0x7C00 // Too large, so infinite
    } else if size < 0x3880_0000 {
        // Too small for all its digits. Adding a half lines up the ones that remain.
        ((f32::from_bits(size) + 0.5).to_bits() - 0x3F00_0000) as u16
    } else {
        ((size - 0x3800_0000 + 0x0FFF + (size >> 13 & 1)) >> 13) as u16
    };
    sign | half
}

#[derive(Debug)]
pub enum Source {
    /// A part of the trained model, and what it is called there.
    Trained(String, Tensor),
    Made(Vec<f32>),
}

#[derive(Debug)]
pub struct Table {
    pub name: String,
    /// Rows come first.
    pub shape: Vec<usize>,
    pub stored: Stored,
    pub source: Source,
}

impl Table {
    fn columns(&self) -> usize {
        self.shape.last().copied().unwrap_or(1)
    }

    fn rows(&self) -> usize {
        self.shape.iter().product::<usize>() / self.columns()
    }

    fn encode(&self, rows: Range<usize>, adapter: &Adapter) -> io::Result<Vec<u8>> {
        let range = rows.start * self.columns()..rows.end * self.columns();
        Ok(match &self.source {
            Source::Made(numbers) => self.stored.encode(&numbers[range]),
            Source::Trained(name, tensor) => {
                let mut numbers = tensor.read(range)?;
                adapter.apply(name, rows.start, &mut numbers);
                self.stored.encode(&numbers)
            }
        })
    }
}

/// One of the two files a model comes in.
#[derive(Debug, Default)]
pub struct Model {
    pub settings: Vec<(String, Value)>,
    pub tables: Vec<Table>,
}

impl Model {
    pub fn set(&mut self, name: &str, value: Value) {
        self.settings.push((name.to_string(), value));
    }

    /// Everything before the numbers, where those of each table start, and where the last end.
    fn layout(&self) -> (Vec<u8>, Vec<u64>, u64) {
        let mut head = b"GGUF".to_vec();
        head.extend(3u32.to_le_bytes());
        head.extend((self.tables.len() as u64).to_le_bytes());
        head.extend((self.settings.len() as u64).to_le_bytes());
        for (name, value) in &self.settings {
            push_text(&mut head, name);
            push_value(&mut head, value);
        }
        let (mut starts, mut end) = (Vec::new(), 0u64);
        for table in &self.tables {
            push_text(&mut head, &table.name);
            head.extend((table.shape.len() as u32).to_le_bytes());
            // Here the columns come first.
            head.extend(table.shape.iter().rev().flat_map(|&size| (size as u64).to_le_bytes()));
            let kind = match table.stored {
                Stored::Whole => 0u32,
                Stored::Half => 1,
                Stored::Bytes => 8,
            };
            head.extend(kind.to_le_bytes());
            head.extend(end.to_le_bytes());
            starts.push(end);
            end += (table.stored.size(table.columns()) * table.rows()) as u64;
            end = end.next_multiple_of(STEP);
        }
        head.resize(head.len().next_multiple_of(STEP as usize), 0);
        let start = head.len() as u64;
        (head, starts.into_iter().map(|at| start + at).collect(), start + end)
    }

    /// Write the file, with all changes from the adapter made. `progress` goes from 0 to 1.
    pub fn write(&self, path: &Path, adapter: &Adapter, progress: impl Fn(f32) + Sync) -> io::Result<()> {
        /// Enough numbers to be worth going to the disk for.
        const PORTION: usize = 4 << 20;
        const MOST_THREADS: usize = 8;

        let (head, starts, size) = self.layout();
        let file = File::create(path)?;
        file.set_len(size)?;
        write_at(&file, &head, 0)?;

        let portions: Vec<(&Table, u64, Range<usize>)> = self
            .tables
            .iter()
            .zip(&starts)
            .flat_map(|(table, &start)| {
                let rows = (PORTION / table.columns()).max(1);
                (0..table.rows()).step_by(rows).map(move |first| {
                    let start = start + (table.stored.size(table.columns()) * first) as u64;
                    (table, start, first..table.rows().min(first + rows))
                })
            })
            .collect();
        let (next, done) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let work = || {
            while let Some((table, start, rows)) = portions.get(next.fetch_add(1, Ordering::Relaxed)) {
                write_at(&file, &table.encode(rows.clone(), adapter)?, *start)?;
                let done = done.fetch_add(1, Ordering::Relaxed) + 1;
                progress(done as f32 / portions.len() as f32);
            }
            Ok(())
        };
        let threads = thread::available_parallelism().map_or(1, |n| n.get()).min(MOST_THREADS);
        thread::scope(|scope| {
            let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
            workers.into_iter().try_for_each(|worker| worker.join().expect("no worker gives up"))
        })
    }
}

fn push_text(to: &mut Vec<u8>, text: &str) {
    to.extend((text.len() as u64).to_le_bytes());
    to.extend(text.as_bytes());
}

fn push_value(to: &mut Vec<u8>, value: &Value) {
    const LIST: u32 = 9;

    let kind: u32 = match value {
        Value::Count(_) => 4,
        Value::Numbers(_) => 5,
        Value::Real(_) => 6,
        Value::Flag(_) => 7,
        Value::Text(_) | Value::Texts(_) => 8,
    };
    let mut list = |length: usize| {
        to.extend(LIST.to_le_bytes());
        to.extend(kind.to_le_bytes());
        to.extend((length as u64).to_le_bytes());
    };
    match value {
        Value::Texts(texts) => {
            list(texts.len());
            texts.iter().for_each(|text| push_text(to, text));
            return;
        }
        Value::Numbers(numbers) => {
            list(numbers.len());
            to.extend(numbers.iter().flat_map(|number| number.to_le_bytes()));
            return;
        }
        _ => to.extend(kind.to_le_bytes()),
    }
    match value {
        Value::Count(count) => to.extend(count.to_le_bytes()),
        Value::Real(number) => to.extend(number.to_le_bytes()),
        Value::Flag(flag) => to.push(u8::from(*flag)),
        Value::Text(text) => push_text(to, text),
        Value::Texts(_) | Value::Numbers(_) => {}
    }
}

fn write_at(file: &File, mut bytes: &[u8], mut at: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        let written = file.seek_write(bytes, at)?;
        bytes = &bytes[written..];
        at += written as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::add_model::weights::tests::new_folder;
    use std::fs;

    #[test]
    fn numbers_are_rounded_the_way_everybody_does() {
        for (number, half) in [
            (0.0, 0x0000),
            (-0.0, 0x8000),
            (1.0, 0x3C00),
            (-2.0, 0xC000),
            (65_504.0, 0x7BFF),
            (65_519.0, 0x7BFF),
            (65_520.0, 0x7C00),
            (f32::NEG_INFINITY, 0xFC00),
            (5.960_464_5e-8, 0x0001),
            (2.980_232_2e-8, 0x0000), // Exactly half of the smallest
            (6.103_515_6e-5, 0x0400),
            (1.0 + 1.0 / 2_048.0, 0x3C00), // In between, and the one below is even
            (1.0 + 3.0 / 2_048.0, 0x3C02), // In between, and the one above is
            (1.0 + 1.001 / 2_048.0, 0x3C01),
        ] {
            assert_eq!(to_half(number), half, "{number}");
        }
        assert_eq!(to_half(f32::NAN) & 0x7C00, 0x7C00);
    }

    #[test]
    fn bytes_share_a_scale() {
        let mut numbers = [0.0f32; 64];
        numbers[0] = 127.0;
        numbers[1] = -63.5;
        numbers[2] = 0.4;
        let bytes = Stored::Bytes.encode(&numbers);
        assert_eq!(bytes.len(), 2 * 34);
        assert_eq!(bytes[..5], [0x00, 0x3C, 127, -64i8 as u8, 0]);
        assert!(bytes[34..].iter().all(|&byte| byte == 0), "silence stays silent");
    }

    #[test]
    fn the_file_is_laid_out_as_described() {
        let mut model = Model::default();
        model.set("a", Value::Count(7));
        model.set("b", Value::Texts(vec!["x".into(), "yz".into()]));
        model.tables.push(Table {
            name: "t".into(),
            shape: vec![2, 3],
            stored: Stored::Half,
            source: Source::Made(vec![1.0, 2.0, 0.0, 0.0, 0.0, -1.0]),
        });
        model.tables.push(Table {
            name: "u".into(),
            shape: vec![1],
            stored: Stored::Whole,
            source: Source::Made(vec![0.5]),
        });
        let folder = new_folder("gguf");
        let path = folder.join("x.gguf");
        let last = std::sync::Mutex::new(0.0f32);
        model.write(&path, &Adapter::default(), |done| {
            let mut last = last.lock().unwrap();
            *last = last.max(done);
        }).unwrap();
        assert_eq!(*last.lock().unwrap(), 1.0);

        let file = fs::read(&path).unwrap();
        let mut head = b"GGUF\x03\0\0\0\x02\0\0\0\0\0\0\0\x02\0\0\0\0\0\0\0".to_vec();
        head.extend(b"\x01\0\0\0\0\0\0\0a\x04\0\0\0\x07\0\0\0");
        head.extend(b"\x01\0\0\0\0\0\0\0b\x09\0\0\0\x08\0\0\0\x02\0\0\0\0\0\0\0");
        head.extend(b"\x01\0\0\0\0\0\0\0x\x02\0\0\0\0\0\0\0yz");
        head.extend(b"\x01\0\0\0\0\0\0\0t\x02\0\0\0\x03\0\0\0\0\0\0\0\x02\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0");
        head.extend(b"\x01\0\0\0\0\0\0\0u\x01\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\x20\0\0\0\0\0\0\0");
        assert_eq!(file[..head.len()], head);
        let start = head.len().next_multiple_of(32);
        assert_eq!(file[start..start + 12], [0, 0x3C, 0, 0x40, 0, 0, 0, 0, 0, 0, 0, 0xBC]);
        assert_eq!(file[start + 32..start + 36], 0.5f32.to_le_bytes());
        assert_eq!(file.len(), start + 64);
        fs::remove_dir_all(&folder).unwrap();
    }
}
