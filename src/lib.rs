// Production code must not panic on input: there are no `unwrap` calls, and
// each remaining `expect` guards an internal invariant (see CONTRIBUTING.md).
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
pub mod api;
pub mod auth;
pub mod batch_pick;
pub mod carrier_labels;
mod command_state;
pub mod concurrency;
pub mod console;
pub mod count_reviews;
pub mod cycle_counts;
pub mod domain;
pub mod gs1;
pub mod icommerce;
pub mod integrations;
pub mod labels;
pub mod native;
pub mod native_api;
pub mod native_store;
pub mod net_guard;
pub mod oms_client;
pub mod oms_fulfillment_api;
pub mod operations;
pub mod order_cancellation;
mod persistence;
pub mod putaway;
pub mod receipts;
pub mod reconciliation_runs;
pub mod replenishment;
pub mod return_qc;
pub mod returns;
pub mod serial_plan;
pub mod serial_reads;
mod serial_store;
pub mod serials;
mod shipments;
pub mod split_fulfillment;
pub mod store;
pub mod transfers;
pub mod units;

pub mod lot_control;
mod lot_store;
pub mod lot_trace;
pub mod master_data;
pub mod mcp;
pub mod work_queues;
pub mod work_tasks;
