//! Signal recording. Every lockstep SYNC appends one sample of the board's
//! signals; a recording is saved as ASAM MDF 4.10 (`.mf4`) or HDF5 (`.h5`).
//!
//! Python:
//! ```python
//! from asammdf import MDF; df = MDF("run.mf4").to_dataframe()
//! import h5py; f = h5py.File("run.h5"); f["signals/D7_red"][:]
//! ```

use std::path::Path;

/// One sample, taken at a SYNC.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Sample {
    /// Virtual time in ns.
    pub t: u64,
    pub red: bool,
    pub green: bool,
    pub blue: bool,
    pub sw1: bool,
    pub sw2: bool,
    /// RV1 ADC value, 0..4095.
    pub rv1: u16,
}

/// Signal names, in record order after the master channel `time`.
pub const SIGNALS: [&str; 6] = ["D7_red", "D7_green", "D7_blue", "SW1", "SW2", "RV1"];

#[derive(Default)]
pub struct Recording {
    pub samples: Vec<Sample>,
    /// ELF the samples came from, stored as file metadata.
    pub source: String,
}

impl Recording {
    pub fn new(source: String) -> Self {
        Self {
            samples: Vec::new(),
            source,
        }
    }

    /// Writes `.mf4`/`.mdf` as MDF4 and `.h5`/`.hdf5` as HDF5.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("mf4" | "mdf") => std::fs::write(path, self.to_mf4()).map_err(|e| e.to_string()),
            Some("h5" | "hdf5") => self.write_hdf5(path),
            _ => Err(format!(
                "{}: use a .mf4 or .h5 extension",
                path.display()
            )),
        }
    }

    fn column(&self, i: usize) -> Vec<u16> {
        self.samples
            .iter()
            .map(|s| match i {
                0 => u16::from(s.red),
                1 => u16::from(s.green),
                2 => u16::from(s.blue),
                3 => u16::from(s.sw1),
                4 => u16::from(s.sw2),
                _ => s.rv1,
            })
            .collect()
    }

    fn write_hdf5(&self, path: &Path) -> Result<(), String> {
        let e = |e: hdf5_metno::Error| e.to_string();
        let file = hdf5_metno::File::create(path).map_err(e)?;
        let attr = |obj: &hdf5_metno::Location, name: &str, value: &str| -> Result<(), String> {
            let v: hdf5_metno::types::VarLenUnicode = value.parse().map_err(|_| "attr")?;
            obj.new_attr::<hdf5_metno::types::VarLenUnicode>()
                .create(name)
                .and_then(|a| a.write_scalar(&v))
                .map_err(e)
        };
        attr(&file, "source", &self.source)?;
        attr(&file, "board", "DEVKIT-MPC5744P")?;
        let group = file.create_group("signals").map_err(e)?;
        let time: Vec<f64> = self.samples.iter().map(|s| s.t as f64 / 1e9).collect();
        let ds = group
            .new_dataset_builder()
            .with_data(&time)
            .create("time")
            .map_err(e)?;
        attr(&ds, "unit", "s")?;
        for (i, name) in SIGNALS.iter().enumerate() {
            let col = self.column(i);
            let ds = if i < 5 {
                let col: Vec<u8> = col.iter().map(|&v| v as u8).collect();
                group.new_dataset_builder().with_data(&col).create(*name)
            } else {
                group.new_dataset_builder().with_data(&col).create(*name)
            }
            .map_err(e)?;
            attr(&ds, "unit", if i == 5 { "counts" } else { "" })?;
        }
        Ok(())
    }

    /// One data group, one channel group: f64 `time` master, then the
    /// signals as unsigned integers. Record: 8 + 5×1 + 2 bytes, padded to 16.
    pub fn to_mf4(&self) -> Vec<u8> {
        const REC: u32 = 16;
        let mut w = Mf4::default();
        // ID block.
        w.buf.extend_from_slice(b"MDF     4.10    DEVKSIL ");
        w.buf.extend_from_slice(&[0; 4]);
        w.buf.extend_from_slice(&410u16.to_le_bytes());
        w.buf.extend_from_slice(&[0; 34]);
        debug_assert_eq!(w.buf.len(), 64);

        let hd = w.block(b"##HD", 6, 32);
        let comment = w.text(
            b"##MD",
            &format!(
                "<HDcomment><TX>DEVKIT-MPC5744P SIL: {}</TX></HDcomment>",
                xml_escape(&self.source)
            ),
        );
        w.link(hd, 5, comment);
        let dg = w.block(b"##DG", 4, 8);
        w.link(hd, 0, dg);
        let cg = w.block(b"##CG", 6, 32);
        w.link(dg, 1, cg);
        let cg_data = cg + 24 + 6 * 8;
        w.put_u64(cg_data + 8, self.samples.len() as u64);
        w.put_u32(cg_data + 24, REC);

        // (name, unit, cn_type, sync_type, data_type, byte_offset, bits)
        let mut chans = vec![("time", "s", 2u8, 1u8, 4u8, 0u32, 64u32)];
        for (i, name) in SIGNALS.iter().enumerate() {
            if i < 5 {
                chans.push((name, "", 0, 0, 0, 8 + i as u32, 1));
            } else {
                chans.push((name, "counts", 0, 0, 0, 13, 16));
            }
        }
        let mut prev: Option<usize> = None;
        for (name, unit, cn_type, sync, dtype, off, bits) in chans {
            let cn = w.block(b"##CN", 8, 72);
            match prev {
                None => w.link(cg, 1, cn),
                Some(p) => w.link(p, 0, cn),
            }
            let tx = w.text(b"##TX", name);
            w.link(cn, 2, tx);
            if !unit.is_empty() {
                let u = w.text(b"##TX", unit);
                w.link(cn, 6, u);
            }
            let d = cn + 24 + 8 * 8;
            w.buf[d] = cn_type;
            w.buf[d + 1] = sync;
            w.buf[d + 2] = dtype;
            w.put_u32(d + 4, off);
            w.put_u32(d + 8, bits);
            prev = Some(cn);
        }

        let dt = w.block(b"##DT", 0, self.samples.len() * REC as usize);
        w.link(dg, 2, dt);
        let mut p = dt + 24;
        for s in &self.samples {
            w.buf[p..p + 8].copy_from_slice(&(s.t as f64 / 1e9).to_le_bytes());
            for (i, b) in [s.red, s.green, s.blue, s.sw1, s.sw2].iter().enumerate() {
                w.buf[p + 8 + i] = u8::from(*b);
            }
            w.buf[p + 13..p + 15].copy_from_slice(&s.rv1.to_le_bytes());
            p += REC as usize;
        }
        w.buf
    }
}

#[derive(Default)]
struct Mf4 {
    buf: Vec<u8>,
}

impl Mf4 {
    /// Appends a zeroed block and returns its offset.
    fn block(&mut self, id: &[u8; 4], links: usize, data: usize) -> usize {
        let at = self.buf.len();
        let len = 24 + links * 8 + data;
        self.buf.extend_from_slice(id);
        self.buf.extend_from_slice(&[0; 4]);
        self.buf.extend_from_slice(&(len as u64).to_le_bytes());
        self.buf.extend_from_slice(&(links as u64).to_le_bytes());
        self.buf.resize(at + len, 0);
        self.buf.resize(self.buf.len().next_multiple_of(8), 0);
        at
    }

    /// A TX or MD block holding NUL-terminated UTF-8.
    fn text(&mut self, id: &[u8; 4], s: &str) -> usize {
        let at = self.block(id, 0, s.len() + 1);
        self.buf[at + 24..at + 24 + s.len()].copy_from_slice(s.as_bytes());
        at
    }

    fn link(&mut self, block: usize, n: usize, target: usize) {
        self.put_u64(block + 24 + n * 8, target as u64);
    }

    fn put_u64(&mut self, at: usize, v: u64) {
        self.buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn put_u32(&mut self, at: usize, v: u32) {
        self.buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_run() -> Recording {
        let mut r = Recording::new("test.elf".into());
        for i in 0..10u64 {
            r.samples.push(Sample {
                t: i * 1_000_000,
                red: i % 2 == 0,
                green: i % 3 == 0,
                blue: false,
                sw1: i > 5,
                sw2: false,
                rv1: (i * 400) as u16,
            });
        }
        r
    }

    #[test]
    fn mf4_layout() {
        let b = sample_run().to_mf4();
        assert_eq!(&b[..8], b"MDF     ");
        assert_eq!(&b[64..68], b"##HD");
        assert_eq!(b.len() % 8, 0);
    }

    #[test]
    fn writes_both_formats() {
        let dir = std::env::temp_dir().join(format!("devkit-rec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let r = sample_run();
        r.save(&dir.join("t.mf4")).unwrap();
        r.save(&dir.join("t.h5")).unwrap();
        assert!(r.save(&dir.join("t.csv")).is_err());
        if std::env::var_os("KEEP_REC").is_none() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
