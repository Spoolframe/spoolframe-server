//! A fixture of tests/it/layering.rs.

#[allow(dead_code)]
pub mod high;
pub mod low;
pub mod inline {
    pub fn h() {}
}
