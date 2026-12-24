//! Pillar is a database-agnostic query and schema framework for Rust.
//!
//! This crate re-exports everything from [`pillar_core`] and provides optional backend
//! integrations and the [`prelude`] module for convenient glob imports.

#[allow(unused_extern_crates)]
extern crate self as pillar;

pub mod prelude;

pub mod macros {
    pub use pillar_macros::*;
}

pub use pillar_core::*;

#[cfg(feature = "duckdb")]
pub mod duckdb {
    pub use pillar_duckdb::*;
}

#[cfg(feature = "clickhouse")]
pub mod clickhouse {
    pub use pillar_clickhouse::*;
}

#[cfg(test)]
mod tests {
    use crate::{
        ast::{CreateMaterializedViewStatement, Statement},
        view::{ViewQuery, ViewSchema},
    };

    #[allow(dead_code)]
    mod latency {
        use crate::prelude::*;

        #[derive(View)]
        #[pillar(
            view = "latency_mv",
            from = "crawl_log",
            materialized,
            engine = "SummingMergeTree",
            partition_by = "tenant_id",
            options(settings = "index_granularity = 1024")
        )]
        pub struct Latency {
            #[pillar(order_by)]
            pub tenant_id: u64,
            #[pillar(order_by)]
            pub bucket: u32,
            #[pillar(aggregate = "sum", source = "duration_ms")]
            pub duration_ms_sum: u64,
        }
    }

    #[test]
    fn test_derived_materialized_view_carries_storage_options() {
        assert_eq!(
            latency::View::create_statement(),
            Statement::create_materialized_view(
                CreateMaterializedViewStatement::new("latency_mv", latency::View::query())
                    .if_not_exists()
                    .option("engine", "SummingMergeTree")
                    .option("order_by", "(tenant_id, bucket)")
                    .option("partition_by", "tenant_id")
                    .option("settings", "index_granularity = 1024"),
            ),
        );
    }
}
