use std::iter::{Extend, IntoIterator};

#[derive(Debug, Default)]
pub struct AnyQueryResult {
    #[doc(hidden)]
    pub rows_affected: u64,
    #[doc(hidden)]
    pub last_insert_id: Option<i64>,
}

impl AnyQueryResult {
    /// Returns the affected row count. Aggregate results saturate at `u64::MAX`.
    pub fn rows_affected(&self) -> u64 {
        self.rows_affected
    }

    pub fn last_insert_id(&self) -> Option<i64> {
        self.last_insert_id
    }
}

impl Extend<AnyQueryResult> for AnyQueryResult {
    fn extend<T: IntoIterator<Item = AnyQueryResult>>(&mut self, iter: T) {
        for elem in iter {
            self.rows_affected = self.rows_affected.saturating_add(elem.rows_affected);
            self.last_insert_id = elem.last_insert_id;
        }
    }
}

#[test]
fn extend_saturates_rows_and_keeps_final_insert_id() {
    let mut total = AnyQueryResult {
        rows_affected: u64::MAX - 3,
        last_insert_id: None,
    };
    total.extend([AnyQueryResult {
        rows_affected: 2,
        last_insert_id: Some(2),
    }]);
    assert_eq!(total.rows_affected(), u64::MAX - 1);
    assert_eq!(total.last_insert_id(), Some(2));

    total.extend([AnyQueryResult {
        rows_affected: 1,
        last_insert_id: Some(3),
    }]);
    assert_eq!(total.rows_affected(), u64::MAX);
    assert_eq!(total.last_insert_id(), Some(3));

    total.extend([
        AnyQueryResult {
            rows_affected: 1,
            last_insert_id: Some(4),
        },
        AnyQueryResult {
            rows_affected: 2,
            last_insert_id: None,
        },
    ]);
    assert_eq!(total.rows_affected(), u64::MAX);
    assert_eq!(total.last_insert_id(), None);
}
