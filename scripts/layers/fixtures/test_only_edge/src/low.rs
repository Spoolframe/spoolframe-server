pub fn f() {}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        crate::high::g()
    }
}
