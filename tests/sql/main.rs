//! SQL queries with DataFusion.

mod command;
mod correctness;
mod keys;
mod pruning_equivalence;
mod pushdown;
mod pushdown_equality;
mod queries;
mod random_queries;
mod session;
mod statistics;
#[path = "../common/table.rs"]
#[allow(dead_code)]
mod table;
