pub fn load() -> usize { 99 }

pub struct Record;
impl Record {
    pub fn load(&self) -> usize { load() }
}

pub fn noise() -> usize {
    let record = Record;
    record.load()
}
