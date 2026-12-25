//! The module paths that clients and the runtime itself use stay stable after
//! the runtime was split into `agentor-session-store`, `agentor-executor`,
//! `agentor-workspace-change` and `agentor-tools-host`.

use agentor_core::Session;

use super::*;

#[test]
fn reexports_match_the_moved_module_paths() {
    let _: fn(&std::path::Path) -> _ = media::MediaStore::new;
    let _: fn(&agentor_tools::Workspace, _) -> _ = project_map::build;
    let _: fn() -> _ = read_only_policy;
    let _: fn() -> _ = tools::read_only_policy;
    let _: fn(&mut Session, _, _) -> _ = project_memory::attach;
    let _: agentor_tools_host::text_generation::TextRequest = text_generation::TextRequest {
        model: String::new(),
        instructions: None,
        prompt: String::new(),
        generation: Default::default(),
        max_response_bytes: 0,
    };
}
