//! Private text files of one scheduled occurrence.
use super::{interaction::ChildInteraction, list_tools::done, TeamProcessError};
use lingxi_core::{
    host::rooted_fs::{self, AtomicWriteOptions, FsError, RootIdentity},
    types::utf16_json::Utf16JsonProjection as Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};
use tool_api::tool_trait::*;

pub(super) const NAME: &str = "TeamScheduleFile";
const MAX_BYTES: usize = 32 * 1024;

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Folder {
    Work,
    Outputs,
}

#[derive(Deserialize)]
#[serde(tag = "action", deny_unknown_fields, rename_all = "snake_case")]
enum Request {
    Read {
        folder: Folder,
        name: String,
    },
    Write {
        folder: Folder,
        name: String,
        text: String,
    },
}

struct Directory {
    path: PathBuf,
    identity: RootIdentity,
}

impl Directory {
    fn open(path: PathBuf) -> Result<Self, TeamProcessError> {
        let identity = rooted_fs::root_identity(&path).map_err(|_| TeamProcessError::Protocol)?;
        Ok(Self { path, identity })
    }

    fn read(&self, name: &Path) -> Result<String, &'static str> {
        let file = rooted_fs::open_read_file_pinned(&self.path, name, Some(&self.identity))
            .map_err(|error| match error {
                FsError::NotFound(_) => "The file does not exist.",
                _ => "The file could not be opened.",
            })?;
        let info = file.metadata().map_err(|_| "The file could not be read.")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if info.nlink() != 1
                || info.mode() & 0o777 != 0o600
                || info.uid() != nix::unistd::geteuid().as_raw()
            {
                return Err("The file is outside the private run's file policy.");
            }
        }
        if info.len() > MAX_BYTES as u64 {
            return Err("The file exceeds 32 KiB.");
        }
        let mut bytes = Vec::new();
        file.take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| "The file could not be read.")?;
        if bytes.len() > MAX_BYTES {
            return Err("The file exceeds 32 KiB.");
        }
        String::from_utf8(bytes).map_err(|_| "Only UTF-8 text files are available.")
    }

    fn write(&self, name: &Path, text: &str) -> Result<(), &'static str> {
        if text.len() > MAX_BYTES {
            return Err("Text must fit in 32 KiB.");
        }
        let options = AtomicWriteOptions {
            overwrite: false,
            create_parents: false,
            dir_mode: rooted_fs::PRIVATE_DIR_MODE,
            file_mode: rooted_fs::PRIVATE_FILE_MODE,
        };
        match rooted_fs::atomic_write_pinned(
            &self.path,
            name,
            text.as_bytes(),
            options,
            &self.identity,
        ) {
            Ok(()) => Ok(()),
            // An interrupted turn can make the same write again.
            Err(FsError::AlreadyExists(_))
                if self.read(name).is_ok_and(|existing| existing == text) =>
            {
                Ok(())
            }
            Err(FsError::AlreadyExists(_)) => {
                Err("This name is taken. Choose a different file name.")
            }
            Err(_) => Err("The file could not be saved in this run."),
        }
    }
}

pub(super) struct ScheduleFiles {
    bridge: Arc<ChildInteraction>,
    work: Directory,
    outputs: Directory,
    schema: Json,
}

impl ScheduleFiles {
    pub(super) fn new(
        bridge: Arc<ChildInteraction>,
        workspace: &Path,
    ) -> Result<Self, TeamProcessError> {
        Ok(Self {
            bridge,
            work: Directory::open(workspace.join("work"))?,
            outputs: Directory::open(workspace.join("outputs"))?,
            schema: generated_builtin_schema(&json!({
                "type":"object","properties":{
                    "action":{"enum":["read","write"],"type":"string"},
                    "folder":{"enum":["work","outputs"],"type":"string"},
                    "name":{"type":"string","maxLength":128,"description":"One file name using ASCII letters, digits, dashes, underscores or dots. Start with a letter or digit."},
                    "text":{"type":"string","description":"For write, the UTF-8 text to save, up to 32 KiB."}},
                "required":["action","folder","name"],"additionalProperties":false
            })),
        })
    }

    fn file(&self, folder: Folder, name: &str) -> Result<(&Directory, String), &'static str> {
        if name.len() > 128
            || !name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return Err("Provide a single file name.");
        }
        Ok(match folder {
            Folder::Work => (&self.work, format!("work/{name}")),
            Folder::Outputs => (&self.outputs, format!("outputs/{name}")),
        })
    }

    fn perform(&self, request: Request) -> Result<Value, &'static str> {
        match request {
            Request::Read { folder, name } => {
                let (directory, path) = self.file(folder, &name)?;
                let text = directory.read(Path::new(&name))?;
                Ok(json!({ "path": path, "text": text }))
            }
            Request::Write { folder, name, text } => {
                let (directory, path) = self.file(folder, &name)?;
                directory.write(Path::new(&name), &text)?;
                Ok(json!({ "path": path, "saved": true }))
            }
        }
    }
}

#[async_trait::async_trait]
impl Tool for ScheduleFiles {
    fn name(&self) -> &str {
        NAME
    }
    fn input_schema(&self) -> &Json {
        &self.schema
    }
    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn is_read_only(&self, input: &Json) -> bool {
        input.string_at("/action") == Some("read")
    }
    fn is_concurrency_safe(&self, input: &Json) -> bool {
        self.is_read_only(input)
    }
    fn max_result_size_chars(&self) -> usize {
        MAX_BYTES * 6 + 512
    }

    async fn description(&self, _: &Json, _: &DescriptionOptions) -> String {
        "Read or save a private text file belonging to this scheduled run.".into()
    }
    async fn prompt(&self, _: &PromptOptions) -> Json {
        "Use work/ for intermediate files and outputs/ for deliverables on the Bot's Mac. Use a new name for a different file. Include the result inline when the Chat needs to see it. Files stay on the Mac and are not Chat attachments.".into()
    }
    async fn check_permissions(
        &self,
        _: &Json,
        _: &tool_api::context::ToolUseContext,
    ) -> permission::PermissionResult {
        permission::PermissionResult::Allow {
            reason: permission::PermissionDecisionReason::Other {
                reason: "The scheduled run owns these two private directories".into(),
            },
            updated_input: None,
            update_destination: None,
            metadata: Default::default(),
        }
    }
    async fn call(
        &self,
        input: Json,
        _: tool_api::context::ToolUseContext,
        _: tool_api::progress::ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        let request = input
            .to_json_string()
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .ok_or_else(|| ToolError::Internal("Invalid scheduled file request.".into()))?;
        self.bridge
            .authorize()
            .await
            .map_err(|_| ToolError::Internal("The scheduled run lost authorization.".into()))?;
        if self.bridge.cancel.is_cancelled() {
            return Err(ToolError::Internal("The scheduled run ended.".into()));
        }
        Ok(match self.perform(request) {
            Ok(result) => done(&result, false),
            Err(message) => done(&json!({ "error": message }), true),
        })
    }
}
