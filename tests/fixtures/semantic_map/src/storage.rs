pub fn load() -> usize { 10 }

pub trait Loader {
    fn load(&self) -> usize;
}

pub struct Store;

impl Loader for Store {
    fn load(&self) -> usize { load() }
}
