use std::{
    collections::BTreeMap,
    io::Error,
    path::{Path, PathBuf},
};

use serde_json::json;

use crate::{
    agent::Conversation,
    skills::{Skill, SkillLoader},
};

pub struct Session {
    #[allow(
        dead_code,
        reason = "retained as ACP session context for future cwd-aware tools"
    )]
    cwd: PathBuf,
    pub conversation: Conversation,
    pub skills_by_name: BTreeMap<String, Skill>,
    next_tool_call_id: u32,
}

impl Session {
    pub fn new<L: SkillLoader>(cwd: PathBuf, skill_loader: &L) -> Result<Session, Error> {
        let mut conversation = Conversation::default();

        let skills_by_name = skill_loader.load_skills()?;

        let skill_message = format!(
            "You have access to the following skills:\n\n{}",
            skills_by_name
                .iter()
                .map(|(name, skill)| format!("- {}: {}", name, skill.description))
                .collect::<Vec<String>>()
                .join("\n")
        );

        if !skills_by_name.is_empty() {
            conversation.messages.push(json!({
                "role": "system",
                "content": skill_message
            }));
        }

        Ok(Session {
            cwd,
            conversation,
            skills_by_name,
            next_tool_call_id: 1,
        })
    }

    pub fn empty(cwd: PathBuf) -> Self {
        Self {
            cwd,
            conversation: Conversation::default(),
            skills_by_name: BTreeMap::new(),
            next_tool_call_id: 1,
        }
    }

    pub fn get_next_tool_id(&mut self) -> String {
        let id = self.next_tool_call_id;
        self.next_tool_call_id += 1;
        id.to_string()
    }

    #[allow(
        dead_code,
        reason = "used to verify retained session context; production consumers are deferred"
    )]
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }
}
