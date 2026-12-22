use crate::adapters::storage::SqliteRepo;

pub fn wire() -> SqliteRepo {
    SqliteRepo::new()
}
