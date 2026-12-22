use crate::contracts::models::Track;

pub fn build() {
    let _ = crate::adapters::storage::SqliteRepo::new();
}
