use crate::deep::pipeline::execute;
use crate::storage::{Loader, Store, load as read_record};

pub fn run() -> usize {
    let storage = Store;
    let input = read_record();
    execute(Loader::load(&storage) + input)
}
