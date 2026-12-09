pub struct Reader;

impl Reader {
    pub fn lookup(&self, key: u32) -> u32 { key + 1 }
}

pub fn tally() -> u32 {
    41
}
