pub mod contracts;
pub mod domain;

macro_rules! make {
    () => {
        mod nested {
            use super::super::adapters::storage;
        }
    };
}
