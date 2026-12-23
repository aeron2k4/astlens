pub fn execute(value: usize) -> usize {
    fn scale(value: usize) -> usize { value * 2 }
    scale(value)
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_execute() { assert_eq!(super::execute(3), 6); }
}
