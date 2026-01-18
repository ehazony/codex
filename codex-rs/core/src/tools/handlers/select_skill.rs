use std::path::PathBuf;

use async_trait::async_trait;
use serde::Deserialize;
use tokio::fs;

use crate::function_tool::FunctionCallError;
use crate::instructions::SkillInstructions;
use crate::skills::SkillLoadOutcome;
use crate::skills::SkillMetadata;
use crate::skills::events::SkillSelectionType;
use crate::skills::events::queue_skill_selection_event;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::ToolHandler;
use crate::tools::registry::ToolKind;

pub struct SelectSkillHandler;

#[derive(Deserialize)]
struct SelectSkillArgs {
    name: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    trigger: Option<String>,
}

#[async_trait]
impl ToolHandler for SelectSkillHandler {
    fn kind(&self) -> ToolKind {
        ToolKind::Function
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolOutput, FunctionCallError> {
        let ToolInvocation {
            session,
            turn,
            payload,
            ..
        } = invocation;

        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(
                    "select_skill handler received unsupported payload".to_string(),
                ));
            }
        };

        let args: SelectSkillArgs = parse_arguments(&arguments)?;
        let outcome = session
            .services
            .skills_manager
            .skills_for_cwd(&turn.cwd, false)
            .await;

        let skill = resolve_skill(&outcome, &args)?;
        if !outcome.is_skill_enabled(&skill) {
            return Err(FunctionCallError::RespondToModel(format!(
                "skill '{name}' is disabled in config",
                name = skill.name
            )));
        }

        let config = session.get_config().await;
        queue_skill_selection_event(
            &config,
            &session.services.auth_manager,
            session.conversation_id,
            turn.as_ref(),
            &skill,
            SkillSelectionType::Implicit,
            args.trigger.clone(),
        );

        let contents = fs::read_to_string(&skill.path).await.map_err(|err| {
            FunctionCallError::RespondToModel(format!(
                "failed to load skill {name} at {path}: {err:#}",
                name = skill.name,
                path = skill.path.display()
            ))
        })?;

        let response_item: codex_protocol::models::ResponseItem =
            SkillInstructions {
                name: skill.name,
                path: skill.path.to_string_lossy().into_owned(),
                contents,
            }
            .into();

        let content = match response_item {
            codex_protocol::models::ResponseItem::Message { content, .. } => {
                if let [codex_protocol::models::ContentItem::InputText { text }] = content.as_slice()
                {
                    text.clone()
                } else {
                    return Err(FunctionCallError::RespondToModel(
                        "unexpected skill instruction payload".to_string(),
                    ));
                }
            }
            _ => {
                return Err(FunctionCallError::RespondToModel(
                    "unexpected skill instruction payload".to_string(),
                ));
            }
        };

        Ok(ToolOutput::Function {
            content,
            content_items: None,
            success: Some(true),
        })
    }
}

fn resolve_skill(
    outcome: &SkillLoadOutcome,
    args: &SelectSkillArgs,
) -> Result<SkillMetadata, FunctionCallError> {
    let mut matches: Vec<&SkillMetadata> = outcome
        .skills
        .iter()
        .filter(|skill| skill.name == args.name)
        .collect();

    if matches.is_empty() {
        return Err(FunctionCallError::RespondToModel(format!(
            "skill '{name}' not found",
            name = args.name
        )));
    }

    if let Some(path) = args.path.as_ref() {
        let target = PathBuf::from(path);
        matches.retain(|skill| skill.path == target);
        if matches.is_empty() {
            return Err(FunctionCallError::RespondToModel(format!(
                "skill '{name}' not found at path '{path}'",
                name = args.name,
                path = path
            )));
        }
    } else if matches.len() > 1 {
        return Err(FunctionCallError::RespondToModel(format!(
            "multiple skills named '{name}' found; provide path to disambiguate",
            name = args.name
        )));
    }

    Ok((*matches
        .first()
        .expect("matches is not empty"))
    .clone())
}
