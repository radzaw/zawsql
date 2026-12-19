//! What a statement did on the server (rows read by index or by scanning, rows written, temporary tables, sorts), from
//! the session's status counters before and after it. Reading the counters is itself a statement that moves some of
//! them, so that cost is measured once per run and taken off every statement's numbers.

use crate::db::Conn;
use crate::error::Result;
use indexmap::IndexMap;

/// Only the first statements of a script are measured, so long scripts don't pay for it.
pub const MAX_STATEMENTS: usize = 50;

/// Values by counter name, in the server's order.
pub type Counters = IndexMap<String, i64>;

const READ: &str = "SHOW SESSION STATUS WHERE Variable_name IN (\
    'Handler_read_first', 'Handler_read_key', 'Handler_read_last', 'Handler_read_next', 'Handler_read_prev', \
    'Handler_read_rnd', 'Handler_read_rnd_next', 'Handler_write', 'Handler_update', 'Handler_delete', \
    'Created_tmp_tables', 'Created_tmp_disk_tables', 'Sort_rows', 'Sort_merge_passes', 'Sort_scan', 'Sort_range', \
    'Select_scan', 'Select_full_join', 'Select_range', 'Select_full_range_join')";

/// The session's counters; not written to the SQL log.
pub async fn read(c: &mut Conn) -> Result<Counters> {
    let rows = c.rows(None, READ, &[]).await?;
    Ok(rows.iter().filter_map(|r| Some((r.opt("Variable_name")?, r.num("Value")?))).collect())
}

/// How much each counter moved, less what reading them costs; counters that didn't move are left out.
pub fn delta(before: &Counters, after: &Counters, overhead: &Counters) -> Counters {
    let of = |c: &Counters, name: &String| c.get(name).copied().unwrap_or(0);
    let moved = |(name, now): (&String, &i64)| (name.clone(), now - of(before, name) - of(overhead, name));
    after.iter().map(moved).filter(|(_, n)| *n > 0).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters<const N: usize>(c: [(&str, i64); N]) -> Counters {
        c.into_iter().map(|(n, v)| (n.to_string(), v)).collect()
    }

    #[test]
    fn delta_takes_off_what_reading_the_counters_costs() {
        let before = counters([("Handler_read_rnd_next", 100), ("Handler_read_key", 5), ("Sort_rows", 0)]);
        let after = counters([("Handler_read_rnd_next", 1130), ("Handler_read_key", 5), ("Sort_rows", 7), ("Created_tmp_tables", 2)]);
        let overhead = counters([("Handler_read_rnd_next", 30), ("Created_tmp_tables", 1)]);
        let expected = counters([("Handler_read_rnd_next", 1000), ("Sort_rows", 7), ("Created_tmp_tables", 1)]);
        assert_eq!(delta(&before, &after, &overhead), expected);
    }

    #[test]
    fn counters_that_did_not_move_or_went_back_are_left_out() {
        let before = counters([("Handler_write", 10), ("Handler_update", 4)]);
        let after = counters([("Handler_write", 10), ("Handler_update", 3)]);
        assert!(delta(&before, &after, &Counters::new()).is_empty());
    }
}
