//! Sub-command implementations, one module per command group.

pub mod agents;
pub mod approval_service;
#[cfg(test)]
#[path = "../../tests/unit/commands/approval_service_drill.rs"]
mod approval_service_drill;
#[cfg(test)]
#[path = "../../tests/unit/commands/approval_service_drill_helpers.rs"]
mod approval_service_drill_helpers;
#[cfg(test)]
#[path = "../../tests/unit/commands/approval_independent_tests.rs"]
mod approval_independent_tests;
pub mod approvals;
pub mod artifact;
pub mod brief;
pub mod browser;
pub mod chat;
pub(crate) mod wake;
#[cfg(test)]
#[path = "../../tests/unit/commands/wake_tests.rs"]
mod wake_tests;
#[cfg(test)]
#[path = "../../tests/unit/commands/c10_mcp_tests/mod.rs"]
mod c10_mcp_tests;
pub(crate) mod chat_drain;
pub mod checkpoint;
pub mod connectors;
pub mod daemon;
pub mod daemon_token;
pub mod digest;
pub mod doctor;
pub mod eval;
pub mod eval_c9_compare;
pub mod eval_c9_judge;
pub mod eval_compaction;
mod eval_heldout;
mod eval_record;
mod eval_repeat;
pub mod eval_p3;
pub mod eval_p1;
pub mod feed;
pub mod goal;
pub mod grants;
pub mod ideas;
pub mod inference;
pub mod init;
pub mod jobs;
pub mod mcp;
pub mod mcp_auth;
pub mod mcp_token;
pub mod memory;
pub mod plan;
pub mod plan_show;
pub mod questions;
pub mod release;
#[cfg(test)]
#[path = "../../tests/unit/commands/release_drill.rs"]
mod release_drill;
#[cfg(test)]
#[path = "../../tests/unit/commands/release_drill_helpers.rs"]
mod release_drill_helpers;
pub mod subagent_run;
pub mod session;
pub mod skills;
pub mod task;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_approval_drill.rs"]
mod task_approval_drill;
pub mod task_control;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_control_drill.rs"]
mod task_control_drill;
pub mod task_delegate;
pub mod task_delegate_reconcile;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_delegation_compare_drill.rs"]
mod task_delegation_compare_drill;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_delegation_drill.rs"]
mod task_delegation_drill;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_delegation_drill_helpers.rs"]
mod task_delegation_drill_helpers;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_delegation_merge_drill.rs"]
mod task_delegation_merge_drill;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_desensitize_drill.rs"]
mod task_desensitize_drill;
pub mod task_driver;
pub(crate) mod task_instruction;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_instruction_tests.rs"]
mod task_instruction_tests;
pub(crate) mod task_gaps;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_gaps_tests.rs"]
mod task_gaps_tests;
pub(crate) mod task_pending;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_subtask_tests.rs"]
mod task_subtask_tests;
pub mod task_heartbeat;
pub mod task_run_failure;
pub mod task_source;
pub mod task_identity;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_identity_tests.rs"]
mod task_identity_tests;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_recovery_tests.rs"]
mod task_recovery_tests;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_driver_tests.rs"]
mod task_driver_tests;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_turn_approval_tests.rs"]
mod task_turn_approval_tests;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_budget_tests.rs"]
mod task_budget_tests;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_read_only_tests.rs"]
mod task_read_only_tests;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_tools_tests.rs"]
mod task_tools_tests;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_submission_tests.rs"]
mod task_submission_tests;
pub mod task_edit;
pub mod task_gather;
pub mod task_invite;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_invite_drill.rs"]
mod task_invite_drill;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_list_drill.rs"]
mod task_list_drill;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_pause_drill.rs"]
mod task_pause_drill;
pub mod task_kinds;
pub(crate) mod task_may_propose;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_compression_drill.rs"]
mod task_compression_drill;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_context_drill.rs"]
mod task_context_drill;
pub mod task_command_edit;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_failure_drill.rs"]
mod task_failure_drill;
pub mod task_orchestration;
pub mod task_orchestration_tools;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_orchestration_tests.rs"]
mod task_orchestration_tests;
pub mod task_plan_mirror;
pub mod task_plan_runner;
pub mod task_react;
pub mod task_react_turn;
pub mod task_replan;
#[cfg(test)]
#[path = "../../tests/unit/commands/p1_plan_drill.rs"]
mod p1_plan_drill;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_command_edit_tests.rs"]
mod task_command_edit_tests;
#[cfg(test)]
#[path = "../../tests/unit/commands/react_script.rs"]
mod react_script;
#[cfg(test)]
#[path = "../../tests/unit/commands/p1_react_drill.rs"]
mod p1_react_drill;
#[cfg(test)]
#[path = "../../tests/unit/commands/p1_submit_drill.rs"]
mod p1_submit_drill;
pub mod task_resident;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_resident_drill.rs"]
mod task_resident_drill;
pub mod task_routing;
pub mod task_run_params;
pub mod task_run_params_child;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_run_params_tests.rs"]
mod task_run_params_tests;
pub mod task_steps;
pub(crate) mod task_turn;
pub(crate) mod task_version;
pub mod task_view;
pub(crate) mod task_waiting;
pub mod task_worker;
#[cfg(test)]
#[path = "../../tests/unit/commands/task_drill.rs"]
mod task_drill;
pub mod tools;
pub mod transport;
pub mod vault;
