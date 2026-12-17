//! Slash-command runtime abstraction (M8-P9).
//!
//! The platform-agnostic command machinery: the [`CommandRegistry`],
//! [`RegistrySlashDispatcher`], parser, argument substitution, data model, and
//! the shared builtin scaffolding ([`builtin_support`] — the locked 81-name
//! table, the `/help` + list renderers, and the per-name unimplemented stub
//! handler).
//!
//! Cross-platform command handlers are available in `builtins` when the
//! `builtin-handlers` feature is enabled. Desktop/mobile composition roots
//! register their platform-specific handlers separately.
//!
//! See spec §19 for the broader slash-command design.

#![forbid(unsafe_code)]

#[cfg(feature = "builtin-handlers")]
pub mod builtins;

mod account_skills;
pub mod argument_substitution;
pub mod builtin_support;
pub mod cd;
#[cfg(feature = "builtin-handlers")]
pub mod cd_permissions;
pub mod describe;
pub mod dispatcher;
pub mod expand;
pub mod markdown_loader;
pub mod mcp_prompts;
pub mod mod_catalog;
pub mod model;
mod native_locale_collation;
pub mod parser;
pub mod registry;
pub mod shell_expansion;
pub mod skill_usage;
#[cfg(feature = "builtin-handlers")]
pub mod workspace_directory;

pub use argument_substitution::{
    generate_progressive_argument_hint, parse_argument_names, parse_arguments,
    substitute_arguments, substitute_arguments_source, FrontmatterArgs, SubstitutionError,
};
pub use describe::format_description_with_source;
pub use dispatcher::{
    BackgroundPromptLauncher, CommandSnapshotFuture, CommandSnapshotProvider, McpPromptResolver,
    ModCommandRunInterceptor, RegistrySlashDispatcher, SkillInvocationObserver,
};
pub use expand::{expand_markdown_command, ExpandCtx, ExpandError};
pub use markdown_loader::{
    build_markdown_command, build_skill_command, command_name_from_path,
    extract_description_from_markdown, load_command_markdown_files, load_skill_markdown_files,
    load_skill_markdown_files_with_roots, parse_command_markdown, parse_skill_command_markdown,
    plugin_prompt_name_metadata, project_dirs_up_to_home, MarkdownCommandFile,
    SkillMarkdownCommandFile,
};
pub use mod_catalog::{
    record_mod_command_settlement, with_mod_command_capture, with_mod_command_context,
    ModCommandExecutor, ModCommandQueue, ModCommandRunContext, RegistryModCommandCatalog,
};
pub use model::*;
pub use native_locale_collation::native_locale_compare_utf16;
pub use parser::{parse_slash_command, ParsedSlashCommand};
pub use registry::{CommandRegistry, NativeHeadlessCatalogContext};
pub use shell_expansion::{
    execute_shell_commands_in_prompt, GitWorktreeContext, ShellExpansionCtx, ShellExpansionError,
    ShellExpansionProvider, ShellOut, ShellPermissionDecision, ShellPermissionGate, ShellRunError,
    ShellRunner,
};
