//! What the kernel says about the memory of this process.

pub struct Area {
    pub writable: bool,
    pub resident_bytes: usize,
}

impl Area {
    /// The mapped area that contains `address`.
    pub fn containing(address: usize) -> Self {
        let areas = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut found = None;
        for line in areas.lines() {
            let mut fields = line.split_whitespace();
            let first = fields.next().unwrap();
            if let Some((from, to)) = first.split_once('-') {
                let bound = |text| usize::from_str_radix(text, 16).unwrap();
                found = (bound(from)..bound(to))
                    .contains(&address)
                    .then(|| fields.next().unwrap().contains('w'));
            } else if let (Some(writable), "Rss:") = (found, first) {
                let kib: usize = fields.next().unwrap().parse().unwrap();
                return Self {
                    writable,
                    resident_bytes: kib * 1024,
                };
            }
        }
        panic!("nothing is mapped at {address:#x}");
    }
}
