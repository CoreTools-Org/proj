use proj::index::persist::{
    DiskIndex, DiskMeta, DiskNode, DiskStat, FileKind, index_from_disk, load, load_index,
    write_index,
};
use std::{env, hint::black_box, io, path::Path, time::Instant};

const FILES: u32 = 100_000;
const DIRS: u32 = 1_000;
const RUNS: usize = 11;

fn fixture() -> DiskIndex {
    let nodes = (0..DIRS + FILES)
        .map(|i| {
            let dir = i < DIRS;
            let kind = u8::from(dir);
            let size = if dir { 0 } else { 1024 };
            let mtime_ns = 1_750_000_000_000_000_000;
            let seq = u64::from(i) + 1;
            DiskNode {
                parent: if dir {
                    0
                } else {
                    1 + (i - DIRS) / (FILES / DIRS)
                },
                name: if dir {
                    format!("package-{i:04}")
                } else {
                    format!("module-{:03}.rs", (i - DIRS) % (FILES / DIRS))
                },
                meta: DiskMeta {
                    kind,
                    perm: if dir { 0o755 } else { 0o644 },
                    size,
                    mtime_ns,
                    ctime_ns: mtime_ns,
                    hash: (!dir).then_some([i as u8; 32]),
                    link: None,
                    git_ro: false,
                },
                stat: DiskStat {
                    dev: 1,
                    ino: seq,
                    size,
                    mtime_ns,
                    ctime_ns: mtime_ns,
                    mode: if dir { 0o40755 } else { 0o100644 },
                },
                domain: 0,
                seq,
            }
        })
        .collect();
    DiskIndex {
        index: [7; 16],
        seq: u64::from(DIRS + FILES),
        resume: None,
        nodes,
    }
}

fn measure<T>(label: &str, mut run: impl FnMut() -> T, count: impl Fn(&T) -> usize) {
    let expected = (DIRS + FILES) as usize;
    assert_eq!(count(&run()), expected);
    let mut samples = [0.0; RUNS];
    for sample in &mut samples {
        let start = Instant::now();
        let loaded = black_box(run());
        *sample = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(count(&loaded), expected);
    }
    samples.sort_by(f64::total_cmp);
    println!(
        "{label}, {RUNS} runs: median {:.2} ms, range {:.2}..{:.2} ms",
        samples[RUNS / 2],
        samples[0],
        samples[RUNS - 1],
    );
}

fn main() -> io::Result<()> {
    let path = env::args_os()
        .nth(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "pass a scratch index path"))?;
    let path = Path::new(&path);
    write_index(path, &fixture())?;
    println!(
        "{FILES} files, {DIRS} directories, {} bytes",
        path.metadata()?.len()
    );
    measure(
        "read, check and deserialize archive",
        || load::<DiskIndex>(path, FileKind::Index).unwrap(),
        |d| d.nodes.len(),
    );
    measure(
        "load index via owned archive",
        || {
            index_from_disk(load::<DiskIndex>(path, FileKind::Index).unwrap())
                .unwrap()
                .0
        },
        |t| t.len(),
    );
    measure(
        "load index into tree",
        || load_index(path).unwrap().0,
        |t| t.len(),
    );
    Ok(())
}
