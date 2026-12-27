//! What the kernel says about the memory of this process.

pub struct Area {
    pub resident_bytes: usize,
    flags: Vec<String>,
}

impl Area {
    /// The mapped area that contains `address`.
    pub fn containing(address: usize) -> Self {
        let areas = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut lines = areas.lines().skip_while(|line| {
            let first = line.split_whitespace().next().unwrap();
            let Some((from, to)) = first.split_once('-') else {
                return true;
            };
            let bound = |text| usize::from_str_radix(text, 16).unwrap();
            !(bound(from)..bound(to)).contains(&address)
        });
        let mut entry = |name| {
            lines
                .find_map(|line| line.strip_prefix(name))
                .unwrap_or_else(|| panic!("nothing is mapped at {address:#x}"))
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let resident_kib: usize = entry("Rss:")[0].parse().unwrap();
        Self {
            resident_bytes: resident_kib * 1024,
            flags: entry("VmFlags:"),
        }
    }

    /// Whether the area has a flag with this name in proc_pid_smaps(5).
    pub fn has(&self, flag: &str) -> bool {
        self.flags.iter().any(|set| set == flag)
    }

    pub fn writable(&self) -> bool {
        self.has("wr")
    }
}
