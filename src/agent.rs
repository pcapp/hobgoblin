use std::collections::{BTreeMap, HashMap};
use std::env;
use std::error::Error;
use std::fmt::Display;

use crate::agent::AgentEvent::{ToolRequested, ToolUpdate};
use crate::agent::EventSinkError::DeliveryFailed;
use crate::agent::ReplyContent::TextContent;
use crate::session::Session;
use crate::skills::Skill;
use crate::tools::{Tool, ToolKind, execute_tool_call, parse_arguments};
use crate::wire::ChatResponse;
use async_openai::Client;
use async_openai::config::OpenAIConfig;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::OnceCell;

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum EventSinkError {
    DeliveryFailed,
}

impl Display for EventSinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeliveryFailed => write!(f, "Event delivery failed"),
        }
    }
}

impl Error for EventSinkError {}

#[allow(dead_code)]
pub(crate) trait AgentEventSink {
    async fn emit(&mut self, event: AgentEvent) -> Result<(), EventSinkError>;
}

pub(crate) struct NoOpAgentEventSink {}

impl AgentEventSink for NoOpAgentEventSink {
    async fn emit(&mut self, _event: AgentEvent) -> Result<(), EventSinkError> {
        Ok(())
    }
}

#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq, Serialize)]
pub enum ReplyContent {
    TextContent { text: String },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    #[allow(unused)]
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq)]
pub enum AgentEvent {
    AssistantText {
        message: String,
    },
    ToolRequested {
        tool_call_id: String,
        title: String,
        name: String,
        kind: ToolKind,
        arguments: BTreeMap<String, String>,
    },
    ToolUpdate {
        tool_call_id: String,
        status: ToolCallStatus,
        content: Vec<ReplyContent>,
    },
}

#[derive(Debug, Default)]
pub struct Conversation {
    pub messages: Vec<Value>,
}

pub(crate) trait Model {
    fn complete(
        &self,
        request: Value,
    ) -> impl std::future::Future<Output = Result<Value, Box<dyn std::error::Error + Send + Sync>>> + Send;
}

impl Model for Client<OpenAIConfig> {
    async fn complete(
        &self,
        request: Value,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.chat().create_byot(request).await?)
    }
}

pub(crate) struct OpenRouterModel {
    client: OnceCell<Client<OpenAIConfig>>,
}

impl OpenRouterModel {
    pub(crate) fn new() -> Self {
        Self {
            client: OnceCell::new(),
        }
    }
}

impl Model for OpenRouterModel {
    async fn complete(
        &self,
        request: Value,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let client = self
            .client
            .get_or_try_init(|| async {
                let base_url = env::var("OPENROUTER_BASE_URL")
                    .unwrap_or_else(|_| "https://openrouter.ai/api/v1".to_string());

                let api_key = env::var("OPENROUTER_API_KEY").map_err(|_| {
                    std::io::Error::other(
                        "OPENROUTER_API_KEY is not set. Configure it in the process environment or a .env file, then restart the agent server."
                    )
                })?;

                let config = OpenAIConfig::new()
                    .with_api_base(base_url)
                    .with_api_key(api_key);

                Ok::<_, std::io::Error>(Client::with_config(config))
            })
            .await?;

        Ok(client.chat().create_byot(request).await?)
    }
}

fn expand_skill_prompt(prompt: &str, skills_by_name: &BTreeMap<String, Skill>) -> String {
    let Some(command) = prompt.split_whitespace().next() else {
        return prompt.to_string();
    };

    let Some(skill_name) = command.strip_prefix('/') else {
        return prompt.to_string();
    };

    match skills_by_name.get(skill_name) {
        Some(skill) => skill.content.clone(),
        None => prompt.to_string(),
    }
}

pub async fn turn<M, S>(
    client: &M,
    session: &mut Session,
    prompt: &str,
    sink: &mut S,
    tools: &HashMap<String, Box<dyn Tool>>,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>>
where
    M: Model,
    S: AgentEventSink,
{
    let tool_specs =
        serde_json::to_value(tools.values().map(|v| v.spec()).collect::<Vec<Value>>())?;

    let expanded_prompt = expand_skill_prompt(prompt, &session.skills_by_name);
    session.conversation.messages.push(json!({
        "role": "user",
        "content": &expanded_prompt.to_string(),
    }));

    const MAX_LOOPS: u8 = 20;

    for _ in 0..MAX_LOOPS {
        let request = json!({
            "messages": session.conversation.messages,
            "model": "anthropic/claude-haiku-4.5",
            "tools": tool_specs,
        });

        tracing::debug!(
          event = "llm_request",
          n_messages = session.conversation.messages.len(),
          payload = %request,
        );

        let response: Value = client.complete(request).await?;
        tracing::debug!(
          event = "llm_response",
          payload = %response,
        );

        let raw_message = response["choices"][0]["message"].clone();

        let response = serde_json::from_value::<ChatResponse>(response)?;

        let Some(choice) = response.choices.first() else {
            return Err(std::io::Error::other("Model returned no choices.").into());
        };

        let message = &choice.message;

        session.conversation.messages.push(raw_message);

        let tool_calls = message.tool_calls.as_deref().unwrap_or_default();

        if tool_calls.is_empty() {
            return match &message.content {
                Some(content) => {
                    let () = sink
                        .emit(AgentEvent::AssistantText {
                            message: content.clone(),
                        })
                        .await?;
                    Ok(content.clone())
                }
                None => Err(std::io::Error::other("Model completed without assistant text").into()),
            };
        } else if let Some(message) = &message.content {
            let () = sink
                .emit(AgentEvent::AssistantText {
                    message: message.clone(),
                })
                .await?;
        }

        for tool_call in tool_calls {
            // Temporary unwrap
            let tool = tools.get(&tool_call.function.name).unwrap();
            let tool_call_id = session.get_next_tool_id();

            let args_by_name = parse_arguments(&tool_call.function.arguments)?;
            let tool_request = ToolRequested {
                tool_call_id: tool_call_id.to_string(),
                title: tool.build_title(&args_by_name),
                name: tool.name().to_string(),
                kind: tool.kind(),
                arguments: parse_arguments(&tool_call.function.arguments)?,
            };
            let () = sink.emit(tool_request).await?;

            let update_event = ToolUpdate {
                tool_call_id: tool_call_id.to_string(),
                status: ToolCallStatus::InProgress,
                content: vec![],
            };

            let () = sink.emit(update_event).await?;

            let result = execute_tool_call(tool_call, tools).await;

            if let Some(error) = result["error"].as_str() {
                eprintln!("Tool call error: {}", error);
                let tool_request = ToolUpdate {
                    tool_call_id: tool_call_id.to_string(),
                    status: ToolCallStatus::Failed,
                    content: vec![TextContent {
                        text: error.to_string(),
                    }],
                };
                let () = sink.emit(tool_request).await?;
            } else {
                let tool_request = ToolUpdate {
                    tool_call_id: tool_call_id.to_string(),
                    status: ToolCallStatus::Completed,
                    content: vec![TextContent {
                        text: result["content"]
                            .as_str()
                            .map_or_else(|| result.to_string(), str::to_owned),
                    }],
                };
                let () = sink.emit(tool_request).await?;
            }

            session.conversation.messages.push(json!({
              "role": "tool",
              "tool_call_id": tool_call.id,
              "content": result.to_string()
            }));
        }
    }

    Err(std::io::Error::other(format!(
        "The agentic loop exceeded the max iterations ({}).",
        MAX_LOOPS,
    ))
    .into())
}

#[cfg(test)]
mod tests {
    use schemars::schema_for;
    use std::{collections::VecDeque, vec};
    use tokio::fs;

    use crate::tools::fail_tool::FailTool;
    use crate::tools::get_tools;
    use crate::tools::read_tool::ReadArgs;
    use crate::{
        agent::AgentEvent::*,
        scripted_model::{
            ScriptedModel,
            TurnResponse::{self, Done},
        },
        test_messages::{assistant_reply, assistant_reply_with_tool_calls, make_tool_call},
    };

    struct TestEventSink {
        events: Vec<AgentEvent>,
    }

    impl TestEventSink {
        fn new() -> Self {
            Self { events: vec![] }
        }
    }

    impl AgentEventSink for TestEventSink {
        async fn emit(&mut self, event: AgentEvent) -> Result<(), EventSinkError> {
            self.events.push(event);
            Ok(())
        }
    }

    use super::*;

    fn empty_session() -> Session {
        let cwd = std::env::current_dir().expect("test should have a current directory");
        Session::empty(cwd)
    }

    #[tokio::test]
    async fn completed_turn_returns_assistant_text() {
        let response = assistant_reply("scripted answer");

        let model = ScriptedModel::new(VecDeque::from([TurnResponse::Done {
            response: response.clone(),
        }]));

        let mut session = empty_session();
        let mut event_sink = TestEventSink::new();

        let tools = get_tools().expect("To retrieve tools");

        let _ = turn(
            &model,
            &mut session,
            "Hello, world!",
            &mut event_sink,
            &tools,
        )
        .await
        .expect("turn should succeed");

        assert_eq!(event_sink.events.len(), 1);
        match &event_sink.events[0] {
            AssistantText { message } => assert_eq!(message, "scripted answer"),
            _ => panic!("Should have received an AssistantText"),
        }
    }

    #[tokio::test]
    async fn second_turn_includes_first_turn_history() {
        let responses = [
            Done {
                response: assistant_reply("first answer"),
            },
            Done {
                response: assistant_reply("second answer"),
            },
        ];

        let model = ScriptedModel::new(VecDeque::from(responses));

        let mut session = empty_session();

        let mut event_sink = TestEventSink::new();

        let tools = get_tools().expect("To retrieve tools");

        turn(
            &model,
            &mut session,
            "first question",
            &mut event_sink,
            &tools,
        )
        .await
        .expect("first turn should succeed");

        turn(
            &model,
            &mut session,
            "second question",
            &mut event_sink,
            &tools,
        )
        .await
        .expect("second turn should succeed");

        let requests = model.requests.lock().unwrap();

        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1]["messages"],
            json!([
                {
                    "role": "user",
                    "content": "first question"
                },
                {
                    "role": "assistant",
                    "content": "first answer",
                    "tool_calls": null
                },
                {
                    "role": "user",
                    "content": "second question"
                }
            ])
        );
    }

    #[tokio::test]
    async fn separate_conversations_do_not_share_messages() {
        let responses = [
            Done {
                response: assistant_reply("first answer"),
            },
            Done {
                response: assistant_reply("second answer"),
            },
        ];

        let model = ScriptedModel::new(VecDeque::from(responses));

        let mut first_session = empty_session();
        let mut first_event_sink = TestEventSink::new();

        let mut second_session = empty_session();
        let mut second_event_sink = TestEventSink::new();

        let tools = get_tools().expect("To retrieve tools");
        turn(
            &model,
            &mut first_session,
            "first question",
            &mut first_event_sink,
            &tools,
        )
        .await
        .expect("first conversation should succeed");

        turn(
            &model,
            &mut second_session,
            "second question",
            &mut second_event_sink,
            &tools,
        )
        .await
        .expect("second conversation should succeed");

        let requests = model.requests.lock().unwrap();

        assert_eq!(
            requests[0]["messages"],
            json!([{
                "role": "user",
                "content": "first question"
            }])
        );

        assert_eq!(
            requests[1]["messages"],
            json!([{
                "role": "user",
                "content": "second question"
            }])
        );
    }

    fn check_assistant_text(event: &AgentEvent, expected: &str) {
        match event {
            AssistantText { message } => assert_eq!(message, expected),
            _ => panic!("Should have received an AssistantText"),
        }
    }

    #[tokio::test]
    async fn tool_requests_with_text_show_agent_text() {
        let expected_tool_call_id = "1";
        let expected_tool_name = "Read";
        let tool_calls = vec![make_tool_call(
            expected_tool_call_id,
            expected_tool_name,
            r#"{"file_path": "src/main.rs"}"#,
        )];
        let responses = [
            Done {
                response: assistant_reply_with_tool_calls("I'll try the test tool.", tool_calls),
            },
            Done {
                response: assistant_reply("The answer is: banana"),
            },
        ];

        let model = ScriptedModel::new(VecDeque::from(responses));

        let mut session = empty_session();
        let mut event_sink = TestEventSink::new();

        let tools = get_tools().expect("To retrieve tools");
        turn(
            &model,
            &mut session,
            "first question",
            &mut event_sink,
            &tools,
        )
        .await
        .expect("first conversation should succeed");

        assert_eq!(event_sink.events.len(), 5);

        check_assistant_text(&event_sink.events[0], "I'll try the test tool.");
        check_tool_requested(
            &event_sink.events[1],
            expected_tool_call_id,
            expected_tool_name,
            "Read src/main.rs",
            &ToolKind::Read,
        );

        let empty_content = Vec::<ReplyContent>::new();
        check_tool_updated(
            &event_sink.events[2],
            expected_tool_call_id,
            &ToolCallStatus::InProgress,
            &empty_content,
        );

        let file_content = read_file_into_text_context("src/main.rs").await;
        let expected_content = vec![file_content];
        check_tool_updated(
            &event_sink.events[3],
            expected_tool_call_id,
            &ToolCallStatus::Completed,
            &expected_content,
        );

        check_assistant_text(&event_sink.events[4], "The answer is: banana");
    }

    #[tokio::test]
    async fn tool_emits_lifecycle_events_for_successful_usage() {
        let expected_tool_call_id = "1";
        let expected_tool_name = "Read";

        let tool_calls = vec![make_tool_call(
            expected_tool_call_id,
            expected_tool_name,
            r#"{"file_path": "src/main.rs"}"#,
        )];
        let responses = [
            Done {
                response: assistant_reply_with_tool_calls("I'll try the read tool.", tool_calls),
            },
            Done {
                response: assistant_reply("The answer is: banana"),
            },
        ];

        let model = ScriptedModel::new(VecDeque::from(responses));

        let mut session = empty_session();
        let mut event_sink = TestEventSink::new();

        let tools = get_tools().expect("To retrieve tools");
        turn(
            &model,
            &mut session,
            "first question",
            &mut event_sink,
            &tools,
        )
        .await
        .expect("first conversation should succeed");

        assert_eq!(event_sink.events.len(), 5);

        check_assistant_text(&event_sink.events[0], "I'll try the read tool.");

        check_tool_requested(
            &event_sink.events[1],
            expected_tool_call_id,
            expected_tool_name,
            "Read src/main.rs",
            &ToolKind::Read,
        );

        let empty_content = Vec::<ReplyContent>::new();
        let file_content = read_file_into_text_context("src/main.rs").await;
        let expected_content = vec![file_content];

        check_tool_updated(
            &event_sink.events[2],
            expected_tool_call_id,
            &ToolCallStatus::InProgress,
            &empty_content,
        );

        check_tool_completed(
            &event_sink.events[3],
            expected_tool_call_id,
            &expected_content,
        );

        check_assistant_text(&event_sink.events[4], "The answer is: banana");
    }

    #[tokio::test]
    async fn tool_emits_failed_event_on_tool_failure() {
        let expected_tool_call_id = "1";
        let expected_tool_name = "Read";

        let failing_read_tool: Box<dyn Tool> = Box::new(FailTool {
            name: expected_tool_name.to_string(),
            kind: ToolKind::Read,
            description: "Read and return the contents of a file".to_string(),
            title: "Read src/main.rs".to_string(),
            params: serde_json::to_value(schema_for!(ReadArgs)).expect("to serialize"),
        });

        let tools = HashMap::<String, Box<dyn Tool>>::from([(
            expected_tool_name.to_string(),
            failing_read_tool,
        )]);

        let tool_calls = vec![make_tool_call(
            expected_tool_call_id,
            expected_tool_name,
            r#"{"file_path": "src/main.rs"}"#,
        )];
        let responses = [
            Done {
                response: assistant_reply_with_tool_calls("I'll try the read tool.", tool_calls),
            },
            Done {
                response: assistant_reply("The answer is: banana"),
            },
        ];

        let model = ScriptedModel::new(VecDeque::from(responses));

        let mut session = empty_session();
        let mut event_sink = TestEventSink::new();

        turn(
            &model,
            &mut session,
            "first question",
            &mut event_sink,
            &tools,
        )
        .await
        .expect("first conversation should succeed");

        assert_eq!(event_sink.events.len(), 5);

        check_assistant_text(&event_sink.events[0], "I'll try the read tool.");

        check_tool_requested(
            &event_sink.events[1],
            expected_tool_call_id,
            expected_tool_name,
            "Read src/main.rs",
            &ToolKind::Read,
        );

        let empty_content = Vec::<ReplyContent>::new();
        check_tool_updated(
            &event_sink.events[2],
            expected_tool_call_id,
            &ToolCallStatus::InProgress,
            &empty_content,
        );

        let expected_content = vec![TextContent {
            text: "Read failed. Error: Test tool error".to_string(),
        }];
        check_tool_updated(
            &event_sink.events[3],
            expected_tool_call_id,
            &ToolCallStatus::Failed,
            &expected_content,
        );

        check_assistant_text(&event_sink.events[4], "The answer is: banana");
    }

    fn check_tool_updated(
        event: &AgentEvent,
        expected_tool_call_id: &str,
        expected_status: &ToolCallStatus,
        expected_content: &[ReplyContent],
    ) {
        match event {
            ToolUpdate {
                tool_call_id,
                status,
                content,
            } => {
                assert_eq!(expected_tool_call_id, tool_call_id);
                assert_eq!(status, expected_status);
                assert_eq!(content, expected_content);
            }
            _ => panic!("Expected a ToolUpdate"),
        }
    }

    fn check_tool_requested(
        event: &AgentEvent,
        expected_tool_call_id: &str,
        expected_tool_name: &str,
        expected_title: &str,
        expected_tool_kind: &ToolKind,
    ) {
        match event {
            ToolRequested {
                tool_call_id,
                title,
                name,
                kind,
                arguments,
            } => {
                assert_eq!(tool_call_id, expected_tool_call_id);
                assert_eq!(title, expected_title);
                assert_eq!(name, expected_tool_name);
                assert_eq!(kind, expected_tool_kind);
                assert_eq!(arguments.len(), 1);
            }
            _ => panic!("Expected a ToolRequested event."),
        }
    }

    async fn read_file_into_text_context(file_path: &str) -> ReplyContent {
        let file = fs::read_to_string(file_path)
            .await
            .expect("src/main.rs should exist");
        TextContent { text: file }
    }

    fn check_tool_completed(
        event: &AgentEvent,
        expected_tool_call_id: &str,
        expected_content: &[ReplyContent],
    ) {
        match event {
            ToolUpdate {
                tool_call_id,
                status,
                content,
            } => {
                assert_eq!(tool_call_id, expected_tool_call_id);
                assert!(matches!(status, ToolCallStatus::Completed));

                assert_eq!(content.len(), expected_content.len());
                for (i, expected) in expected_content.iter().enumerate() {
                    assert_eq!(&content[i], expected);
                }
            }
            _ => panic!("Expected a ToolUpdated event."),
        }
    }
}
