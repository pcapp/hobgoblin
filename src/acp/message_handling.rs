use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{
    mpsc,
    oneshot::{self, Receiver},
};

use crate::agent::{
    AgentEvent::{ToolRequested, ToolUpdate},
    ReplyContent::TextContent,
};
use crate::agent::{ReplyContent, ToolCallStatus};
use crate::tools::{ToolKind, get_tools};
use crate::{
    acp::{
        ConnectionState, Request,
        errors::RequestError::{self},
        json_rpc::{ErrorResponse, Notification, SuccessResponse},
        schema::{
            CancelParams, InitializeParams, NewSessionParams, PromptContentBlock, PromptParams,
        },
        session_registry::{SessionEntry, SessionId, get_session},
    },
    agent::{self, AgentEventSink, EventSinkError, Model},
    session::Session,
};

#[allow(dead_code)]
struct AcpEventSink {
    sender: mpsc::Sender<Value>,
    session_id: SessionId,
}

impl AgentEventSink for AcpEventSink {
    async fn emit(&mut self, event: agent::AgentEvent) -> Result<(), EventSinkError> {
        use crate::agent::AgentEvent::AssistantText;

        match event {
            AssistantText { message } => {
                let session_update =
                    build_agent_message_chunk(&self.session_id.0.to_string(), &message);

                self.sender
                    .send(session_update)
                    .await
                    .map_err(|_| EventSinkError::DeliveryFailed)?;
            }

            ToolRequested {
                tool_call_id,
                title,
                name,
                kind,
                arguments: _,
            } => {
                let notification = build_tool_requested_notification(
                    &self.session_id.0.to_string(),
                    &tool_call_id,
                    &title,
                    &name,
                    kind,
                );

                self.sender
                    .send(notification)
                    .await
                    .map_err(|_| EventSinkError::DeliveryFailed)?;
            }
            ToolUpdate {
                tool_call_id,
                status,
                content,
            } => {
                let notification = build_tool_update(
                    &self.session_id.0.to_string(),
                    &tool_call_id,
                    &status,
                    &content,
                );

                self.sender
                    .send(notification)
                    .await
                    .map_err(|_| EventSinkError::DeliveryFailed)?;
            }
        }
        Ok(())
    }
}

pub fn build_agent_message_chunk(session_id: &str, update: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId":session_id,
            "update": {
                "content": {
                    "type": "text",
                    "text": update
                },
                "sessionUpdate": "agent_message_chunk",
            }
        }
    })
}

pub fn domain_event_kind_to_acp(kind: &ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Execute => "execute",
    }
}

pub fn build_tool_requested_notification(
    session_id: &str,
    call_id: &str,
    title: &str,
    name: &str,
    kind: ToolKind,
) -> Value {
    serde_json::json!({
      "jsonrpc": "2.0",
      "method": "session/update",
      "params": {
        "sessionId": session_id,
        "update": {
          "sessionUpdate": "tool_call",
          "toolCallId": call_id,
          "title": title,
          "name": name,
          "kind": domain_event_kind_to_acp(&kind),
          "status": "pending"
        }
      }
    })
}

fn serialize_content_to_acp(content: &ReplyContent) -> Value {
    match &content {
        TextContent { text } => {
            serde_json::json!({
                "type": "content",
                "content": {
                    "type": "text",
                    "text": text
                }
            })
        }
    }
}

pub fn build_tool_update(
    session_id: &str,
    call_id: &str,
    status: &ToolCallStatus,
    content: &[ReplyContent],
) -> Value {
    serde_json::json!({
      "jsonrpc": "2.0",
      "method": "session/update",
      "params": {
        "sessionId": session_id,
        "update": {
          "sessionUpdate": "tool_call_update",
          "toolCallId": call_id,
          "status": status,
          "content": &content.iter().map(serialize_content_to_acp).collect::<Vec<Value>>()
        }
      }
    })
}

fn build_success_response(request_id: Value, result: Value) -> Result<Value, RequestError> {
    let response = SuccessResponse {
        jsonrpc: String::from("2.0"),
        id: request_id,
        result,
    };

    serde_json::to_value(response).map_err(|e| RequestError::InternalError {
        message: e.to_string(),
    })
}

pub async fn dispatch_request<M: Model + Send + Sync + 'static>(
    request: Request<Value>,
    state: &mut ConnectionState,
    model: &Arc<M>,
    sender: &mpsc::Sender<Value>,
) -> Result<Option<Value>, RequestError> {
    let request_id = request.id.clone();

    if request.method == "initialize" {
        let result = handle_initialize(&request, state).await?;
        let response = build_success_response(request.id, result)?;

        return Ok(Some(response));
    }

    if !state.initialized {
        return Err(RequestError::ConnectionNotInitialized);
    }

    if request.method == "session/new" {
        let result = handle_new_session(request, state).await?;
        let response = build_success_response(request_id, result)?;

        Ok(Some(response))
    } else if request.method == "session/prompt" {
        let () = handle_prompt(request, state, model, sender).await?;

        Ok(None)
    } else {
        Err(RequestError::MethodNotFound)
    }
}

pub async fn handle_initialize(
    request: &Request<Value>,
    state: &mut ConnectionState,
) -> Result<Value, RequestError> {
    let params = request.params.clone().unwrap_or(Value::Null);

    serde_json::from_value::<InitializeParams>(params)?;
    state.initialized = true;
    let result = serde_json::json!({
        "protocolVersion": 1,
        "agentCapabilities": {},
        "authMethods": []
    });

    Ok(result)
}

pub async fn handle_new_session(
    request: Request<Value>,
    state: &mut ConnectionState,
) -> Result<Value, RequestError> {
    let params = request.params.unwrap_or(Value::Null);
    let NewSessionParams {
        cwd,
        mcp_servers: _,
    } = serde_json::from_value::<NewSessionParams>(params)?;

    if !cwd.is_absolute() {
        return Err(RequestError::InvalidParams);
    }

    let session_id = SessionId::new();
    let session_entry = Arc::new(SessionEntry::new(Session::empty(cwd)));

    {
        let mut sessions = state.sessions.write().await;
        sessions.insert(session_id.clone(), session_entry);
    }

    let result = serde_json::json!({
        "sessionId": session_id,
    });

    Ok(result)
}

pub async fn handle_prompt<M: Model + Send + Sync + 'static>(
    request: Request<Value>,
    state: &mut ConnectionState,
    model: &Arc<M>,
    sender: &mpsc::Sender<Value>,
) -> Result<(), RequestError> {
    let value = request.params.unwrap_or(Value::Null);
    let request_id = request.id.clone();
    let (session_id, prompt) = parse_prompt_params(Some(value))?;

    return match get_session(&state.sessions, &session_id).await {
        Some(session_entry) => {
            let model = model.clone();
            let sender = sender.clone();

            let (stop_sender, stop_receiver) = oneshot::channel::<()>();

            {
                let mut turn_stop = session_entry.active_turn_stop.lock().await;
                turn_stop.replace(stop_sender);
            }

            tokio::spawn(async move {
                let result = issue_prompt(
                    request.id,
                    &model,
                    &sender,
                    session_entry,
                    &prompt,
                    session_id,
                    stop_receiver,
                )
                .await;

                if let Err(error) = result
                    && let Ok(value) = serde_json::to_value(ErrorResponse::from(error, request_id))
                {
                    let _ = sender.send(value).await;
                };
            });

            Ok(())
        }
        None => Err(RequestError::ResourceNotFound),
    };
}

fn parse_prompt_params(params: Option<Value>) -> Result<(SessionId, String), RequestError> {
    let PromptParams { session_id, prompt } = serde_json::from_value(params.unwrap_or(Value::Null))
        .map_err(|_| RequestError::InvalidParams)?;

    if prompt.is_empty() {
        return Err(RequestError::InvalidParams);
    }

    let prompt = join_text_blocks(prompt).ok_or(RequestError::InvalidParams)?;

    Ok((session_id, prompt))
}

fn join_text_blocks(blocks: Vec<PromptContentBlock>) -> Option<String> {
    let mut text_blocks = Vec::new();

    for block in blocks {
        match block {
            PromptContentBlock::Text { text } => text_blocks.push(text),
            PromptContentBlock::Unsupported => return None,
        }
    }

    Some(text_blocks.join("\n"))
}

pub async fn issue_prompt<M: Model + Send + Sync + 'static>(
    request_id: Value,
    model: &Arc<M>,
    sender: &mpsc::Sender<Value>,
    session_entry: Arc<SessionEntry>,
    prompt: &str,
    session_id: SessionId,
    stop_receiver: Receiver<()>,
) -> Result<(), RequestError> {
    let mut session_guard = session_entry.session.lock().await;
    let history_length = session_guard.conversation.messages.len();

    let mut event_sink = AcpEventSink {
        sender: sender.clone(),
        session_id,
    };

    let turn_result = tokio::select! {
        biased;
        _ = stop_receiver => {
            None
        }

        result = async {
            let tools = get_tools().expect("To retrieve tools");
            agent::turn(model.as_ref(), &mut session_guard, prompt, &mut event_sink, &tools).await
        } => {
            Some(result)
        }
    };

    {
        // Clear the active-turn cancellation sender.
        let mut turn_stop = session_entry.active_turn_stop.lock().await;
        let _ = turn_stop.take();
    }

    match turn_result {
        Some(result) => {
            let _ = match result {
                Ok(answer) => answer,
                Err(error) => {
                    let message = format!("Request {} failed: {error}", request_id);

                    return Err(RequestError::InternalError { message });
                }
            };

            let response = SuccessResponse {
                jsonrpc: String::from("2.0"),
                id: request_id.clone(),
                result: serde_json::json!({
                    "stopReason": "end_turn"
                }),
            };

            sender
                .send(serde_json::to_value(response)?)
                .await
                .map_err(|error| {
                    let message = format!("Request {} failed: {error}", request_id);
                    RequestError::InternalError { message }
                })?;

            Ok(())
        }
        None => {
            session_guard.conversation.messages.truncate(history_length);

            let response = SuccessResponse {
                jsonrpc: String::from("2.0"),
                id: request_id.clone(),
                result: serde_json::json!({
                    "stopReason": "cancelled"
                }),
            };

            sender
                .send(serde_json::to_value(response)?)
                .await
                .map_err(|error| {
                    let message = format!("Request {} failed: {error}", request_id);
                    RequestError::InternalError { message }
                })?;

            Ok(())
        }
    }
}

pub async fn handle_notification(notification: Notification<Value>, state: &mut ConnectionState) {
    if notification.method == "session/cancel" {
        handle_cancel(notification, state).await
    }
}

async fn handle_cancel(notification: Notification<Value>, state: &mut ConnectionState) {
    let params = notification.params.unwrap_or(Value::Null);

    // todo: What does ACP say about notification errors?
    if let Ok(params) = serde_json::from_value::<CancelParams>(params)
        && let Some(session) = get_session(&state.sessions, &params.session_id).await
    {
        let turn_stop = {
            let mut guard = session.active_turn_stop.lock().await;
            guard.take()
        };

        if let Some(turn_stop) = turn_stop {
            let _ = turn_stop.send(());
        }
    }
}

#[cfg(test)]
mod test {
    use std::{collections::VecDeque, path::PathBuf, sync::Arc};

    use serde_json::Value;
    use tokio::sync::{mpsc, oneshot};
    use uuid::Uuid;

    use crate::{
        acp::{
            ConnectionState, Request,
            errors::RequestError,
            json_rpc::INTERNAL_ERROR_CODE,
            message_handling::{
                build_tool_requested_notification, build_tool_update, dispatch_request,
                handle_prompt, issue_prompt, join_text_blocks, parse_prompt_params,
            },
            schema::PromptContentBlock,
            session_registry::{SessionEntry, SessionId},
        },
        agent::{Model, ReplyContent, ToolCallStatus},
        scripted_model::{
            ScriptedModel,
            TurnResponse::{Done, Error},
        },
        session::Session,
        test_messages::{assistant_reply, make_prompt_request},
        tools::ToolKind,
    };

    struct InertModel;

    impl Model for InertModel {
        async fn complete(
            &self,
            _request: Value,
        ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
            panic!("Should not be called")
        }
    }

    #[tokio::test]
    async fn session_creation_before_initialization_is_rejected() {
        let request = Request {
            id: serde_json::json!(1),
            method: String::from("session/new"),
            params: Some(serde_json::json!({
                "cwd": "/tmp",
                "mcpServers": [],
            })),
        };

        let mut state = ConnectionState::new();
        let model = Arc::new(InertModel);
        let (sender, _) = mpsc::channel(2);

        let response = dispatch_request(request, &mut state, &model, &sender)
            .await
            .expect_err("invalid connection error");

        assert!(matches!(response, RequestError::ConnectionNotInitialized));
        assert!(state.sessions.read().await.is_empty());
    }

    #[tokio::test]
    async fn session_creation_rejects_malformed_mcp_server_field() {
        let request = Request {
            id: serde_json::json!(1),
            method: String::from("session/new"),
            params: Some(serde_json::json!({
                "cwd": "/tmp",
                "mcpServers": "bogus",
            })),
        };

        let mut state = ConnectionState::new();
        state.initialized = true;
        let model = Arc::new(InertModel);
        let (sender, _) = mpsc::channel(2);

        let response = dispatch_request(request, &mut state, &model, &sender)
            .await
            .expect_err("request was malformed");

        assert!(matches!(response, RequestError::InvalidParams));

        {
            let registry = state.sessions.read().await;
            assert_eq!(registry.len(), 0);
        }
    }

    #[tokio::test]
    async fn session_creation_rejects_relative_working_directory() {
        let request = Request {
            id: serde_json::json!(1),
            method: String::from("session/new"),
            params: Some(serde_json::json!({
                "cwd": "relative/path",
                "mcpServers": [],
            })),
        };

        let mut state = ConnectionState::new();
        state.initialized = true;

        let model = Arc::new(InertModel);
        let (sender, _) = mpsc::channel(2);

        let response = dispatch_request(request, &mut state, &model, &sender)
            .await
            .expect_err("relative paths are invalid");

        {
            let registry = state.sessions.read().await;
            assert_eq!(registry.len(), 0);
        }

        assert!(matches!(response, RequestError::InvalidParams));
    }

    #[tokio::test]
    async fn session_creation_returns_distinct_independent_sessions() {
        let mut state = ConnectionState::new();
        state.initialized = true;

        fn make_request(request_id: u64, cwd: String) -> Request<Value> {
            Request {
                id: serde_json::json!(request_id),
                method: String::from("session/new"),
                params: Some(serde_json::json!({
                    "cwd": cwd,
                    "mcpServers": [],
                })),
            }
        }

        let first_request = make_request(1, "/tmp/session_one".to_string());
        let second_request = make_request(2, "/tmp/session_two".to_string());

        let model = Arc::new(InertModel);
        let (sender, _) = mpsc::channel(2);

        let first_response = dispatch_request(first_request, &mut state, &model, &sender)
            .await
            .expect("dispatch should succeed")
            .expect("request should produce a response");

        let second_response = dispatch_request(second_request, &mut state, &model, &sender)
            .await
            .expect("dispatch should succeed")
            .expect("request should produce a response");

        assert_eq!(first_response["id"], serde_json::json!(1));
        assert_eq!(second_response["id"], serde_json::json!(2));

        let first_session_id: SessionId =
            serde_json::from_value(first_response["result"]["sessionId"].clone())
                .expect("session ID should be a valid UUID");
        let second_session_id: SessionId =
            serde_json::from_value(second_response["result"]["sessionId"].clone())
                .expect("session ID should be a valid UUID");

        assert_ne!(first_session_id, second_session_id);

        let (first_session_entry, second_session_entry) = {
            let registry = state.sessions.read().await;

            assert_eq!(registry.len(), 2);

            (
                registry
                    .get(&first_session_id)
                    .cloned()
                    .expect("returned session ID should exist in the registry"),
                registry
                    .get(&second_session_id)
                    .cloned()
                    .expect("returned session ID should exist in the registry"),
            )
        };

        {
            let first_session = first_session_entry.session.lock().await;
            assert_eq!(
                first_session.cwd(),
                std::path::Path::new("/tmp/session_one")
            );
            assert!(first_response.get("error").is_none());
        }

        {
            let second_session = second_session_entry.session.lock().await;

            assert_eq!(
                second_session.cwd(),
                std::path::Path::new("/tmp/session_two")
            );
            assert!(second_response.get("error").is_none());
        }
    }

    #[tokio::test]
    async fn session_creation_returns_id_and_retains_working_directory() {
        let request = Request {
            id: serde_json::json!(1),
            method: String::from("session/new"),
            params: Some(serde_json::json!({
                "cwd": "/tmp",
                "mcpServers": [],
            })),
        };

        let mut state = ConnectionState::new();
        state.initialized = true;
        let model = Arc::new(InertModel);
        let (sender, _) = mpsc::channel(2);

        let response = dispatch_request(request, &mut state, &model, &sender)
            .await
            .expect("dispatch should succeed")
            .expect("request should produce a response");

        assert_eq!(response["id"], serde_json::json!(1));
        let session_id: SessionId = serde_json::from_value(response["result"]["sessionId"].clone())
            .expect("session ID should be a valid UUID");

        let session_entry = {
            let registry = state.sessions.read().await;

            registry
                .get(&session_id)
                .cloned()
                .expect("returned session ID should exist in the registry")
        };

        let session = session_entry.session.lock().await;

        assert_eq!(session.cwd(), std::path::Path::new("/tmp"));
        assert!(response.get("error").is_none());
    }

    #[tokio::test]
    async fn session_prompt_request_rejected_with_malformed_prompt_parameters() {
        let mut state = ConnectionState::new();
        state.initialized = true;

        let value = serde_json::json!({
          "jsonrpc": "2.0",
          "id": 3,
          "method": "session/prompt",
          "params": {
              "sessionId": "00000000-0000-0000-0000-000000000001",
              "prompt": []
          }
        });
        let request: Request<Value> = serde_json::from_value(value).expect("to parse as JSON-RPC");
        let model = Arc::new(InertModel);
        let (sender, _receiver) = mpsc::channel(2);

        let result = dispatch_request(request, &mut state, &model, &sender)
            .await
            .expect_err("bad prompt parameters");

        assert!(matches!(result, RequestError::InvalidParams));
    }

    #[tokio::test]
    async fn session_prompt_request_rejected_with_missing_session() {
        let mut state = ConnectionState::new();
        state.initialized = true;

        let session_id = "00000000-0000-0000-0000-000000000001";
        let value = make_prompt_request(3, session_id, "What is 1+1?");
        let request: Request<Value> = serde_json::from_value(value).expect("to parse as JSON-RPC");
        let model = Arc::new(InertModel);
        let (sender, _receiver) = mpsc::channel(2);

        let result = dispatch_request(request, &mut state, &model, &sender)
            .await
            .expect_err("session not found");

        assert!(matches!(result, RequestError::ResourceNotFound));
    }

    #[tokio::test]
    async fn session_prompt_runs_model_and_retains_conversation() {
        let responses = [Done {
            response: assistant_reply("scripted answer"),
        }];
        let model = ScriptedModel::new(VecDeque::from(responses));
        let session_id = "00000000-0000-0000-0000-000000000001";
        let session_entry = Arc::new(SessionEntry::new(Session::empty(PathBuf::from("/tmp"))));

        let mut state = ConnectionState::new();
        {
            let mut registry = state.sessions.write().await;
            let uuid = Uuid::parse_str(session_id).expect("to be a valid UUID");
            let session_id = SessionId(uuid);

            registry.insert(session_id, Arc::clone(&session_entry));
        }
        state.initialized = true;

        let session_id = "00000000-0000-0000-0000-000000000001";
        let value = make_prompt_request(3, session_id, "What is 1+1?");
        let request: Request<Value> = serde_json::from_value(value).expect("to parse as JSON-RPC");
        let model = Arc::new(model);
        let (sender, mut receiver) = mpsc::channel(2);

        let dispatch_result = dispatch_request(request, &mut state, &model, &sender)
            .await
            .expect("dispatch should succeed");

        drop(sender);

        assert!(
            dispatch_result.is_none(),
            "spawned prompt handling should send through the writer channel"
        );

        let update = receiver
            .recv()
            .await
            .expect("to receive an agent_updated_message");

        assert_eq!(update["jsonrpc"], "2.0");
        assert_eq!(update["method"], "session/update");
        assert!(update.get("id").is_none());
        assert_eq!(
            update["params"]["update"]["sessionUpdate"],
            "agent_message_chunk"
        );
        assert_eq!(update["params"]["update"]["content"]["type"], "text");
        assert_eq!(
            update["params"]["sessionId"],
            "00000000-0000-0000-0000-000000000001"
        );
        assert_eq!(
            update["params"]["update"]["content"]["text"],
            "scripted answer"
        );

        let result = receiver
            .recv()
            .await
            .expect("prompt should send a final response");

        assert_eq!(result["jsonrpc"], "2.0");
        assert_eq!(result["id"], serde_json::json!(3));
        assert!(
            result.get("error").is_none(),
            "a result response must not contain an error"
        );
        assert_eq!(result["result"]["stopReason"], "end_turn");

        {
            let guard = session_entry.active_turn_stop.lock().await;
            assert!(guard.is_none());
        }
        let session_guard = session_entry.session.lock().await;
        assert_eq!(session_guard.conversation.messages.len(), 2);

        assert_eq!(session_guard.conversation.messages[0]["role"], "user");
        assert_eq!(
            session_guard.conversation.messages[0]["content"],
            "What is 1+1?"
        );

        assert_eq!(session_guard.conversation.messages[1]["role"], "assistant");
        assert_eq!(
            session_guard.conversation.messages[1]["content"],
            "scripted answer"
        );
    }

    #[tokio::test]
    async fn session_prompt_runs_sends_an_error_if_the_model_call_fails() {
        let responses = [Error {
            error: Box::new(std::io::Error::other("simulated failure")),
        }];

        let model = ScriptedModel::new(VecDeque::from(responses));
        let session_id = "00000000-0000-0000-0000-000000000001";
        let session_entry = Arc::new(SessionEntry::new(Session::empty(PathBuf::from("/tmp"))));

        let mut state = ConnectionState::new();
        {
            let mut registry = state.sessions.write().await;
            let uuid = Uuid::parse_str(session_id).expect("to be a valid UUID");
            let session_id = SessionId(uuid);

            registry.insert(session_id, Arc::clone(&session_entry));
        }
        state.initialized = true;

        let session_id = "00000000-0000-0000-0000-000000000001";
        let value = make_prompt_request(3, session_id, "What is 1+1?");
        let request: Request<Value> = serde_json::from_value(value).expect("to parse as JSON-RPC");
        let model = Arc::new(model);
        let (sender, mut receiver) = mpsc::channel(2);

        let dispatch_result = dispatch_request(request, &mut state, &model, &sender)
            .await
            .expect("dispatch should succeed");

        drop(sender);

        assert!(
            dispatch_result.is_none(),
            "spawned prompt handling should send through the writer channel"
        );

        let error = tokio::time::timeout(tokio::time::Duration::from_secs(1), receiver.recv())
            .await
            .expect("to complete in time")
            .expect("to get an error");

        assert_eq!(error["jsonrpc"], "2.0");
        assert_eq!(error["id"], serde_json::json!(3));
        assert_eq!(error["error"]["code"], INTERNAL_ERROR_CODE);
        assert!(
            error.get("result").is_none(),
            "an error response must not contain a result"
        );
        assert_eq!(
            error["error"]["message"],
            "Request 3 failed: simulated failure"
        );
    }

    // Notes:
    // This test uses #[tokio::test]s default singe-threaded runtime.
    // test
    //   → handle_prompt
    //       → queue spawned task
    //       → return
    //   → try_lock and assert
    // This test works because handle_prompt does not yield to tokio
    // after spawning the task for issue_prompt. It allows the test
    // to immediately check the session cancellation signal.
    #[tokio::test]
    async fn session_prompt_registers_cancellation_before_task_runs() {
        let responses = [Done {
            response: assistant_reply("shouldn't see me"),
        }];
        let model = ScriptedModel::new(VecDeque::from(responses));
        let session_id = "00000000-0000-0000-0000-000000000001";
        let session_entry = Arc::new(SessionEntry::new(Session::empty(PathBuf::from("/tmp"))));

        let mut state = ConnectionState::new();
        {
            let mut registry = state.sessions.write().await;
            let uuid = Uuid::parse_str(session_id).expect("to be a valid UUID");
            let session_id = SessionId(uuid);

            registry.insert(session_id, Arc::clone(&session_entry));
        }
        state.initialized = true;

        let value = make_prompt_request(3, session_id, "What is 1+1?");
        let request: Request<Value> = serde_json::from_value(value).expect("to parse as JSON-RPC");
        let model = Arc::new(model);
        let (sender, _receiver) = mpsc::channel(2);

        let result = handle_prompt(request, &mut state, &model, &sender).await;
        result.expect("to be successful");

        {
            let guard = session_entry
                .active_turn_stop
                .try_lock()
                .expect("to get the lock");
            assert!(guard.is_some())
        }
    }

    #[tokio::test]
    async fn issue_prompt_favors_cancellation_in_race_tie() {
        let responses = [Error {
            error: Box::new(std::io::Error::other("scripted model error")),
        }];
        let model = ScriptedModel::new(VecDeque::from(responses));
        let string_session_id = "00000000-0000-0000-0000-000000000001";
        let session_entry = Arc::new(SessionEntry::new(Session::empty(PathBuf::from("/tmp"))));

        let uuid = Uuid::parse_str(string_session_id).expect("to be a valid UUID");
        let session_id = SessionId(uuid);

        let mut state = ConnectionState::new();
        {
            let mut registry = state.sessions.write().await;
            registry.insert(session_id.clone(), Arc::clone(&session_entry));
        }
        state.initialized = true;

        let value = make_prompt_request(3, string_session_id, "What is 1+1?");
        let request: Request<Value> = serde_json::from_value(value).expect("to parse as JSON-RPC");
        let model = Arc::new(model);
        let (sender, mut receiver) = mpsc::channel(2);

        let (stop_sender, stop_receiver) = oneshot::channel::<()>();
        stop_sender.send(()).expect("to send the signal");

        let result = issue_prompt(
            request.id.clone(),
            &model,
            &sender,
            session_entry,
            "What is 1+1?",
            session_id,
            stop_receiver,
        )
        .await;
        result.expect("to not be an error");

        let response = receiver
            .recv()
            .await
            .expect("prompt should send a final response");

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], request.id);
        assert!(
            response.get("error").is_none(),
            "a response response must not contain an error"
        );
        assert_eq!(response["result"]["stopReason"], "cancelled");
    }

    #[test]
    fn join_text_blocks_joins_text_with_a_newline() {
        let blocks = vec![
            PromptContentBlock::Text {
                text: "first".to_string(),
            },
            PromptContentBlock::Text {
                text: "second".to_string(),
            },
        ];

        let joined = join_text_blocks(blocks).expect("one joined text");
        assert_eq!("first\nsecond".to_string(), joined);
    }

    #[test]
    fn join_text_blocks_rejects_unsupported_blocks() {
        let blocks = vec![
            PromptContentBlock::Text {
                text: "text".to_string(),
            },
            PromptContentBlock::Unsupported,
        ];

        let joined = join_text_blocks(blocks);
        assert_eq!(None, joined);
    }

    #[test]
    fn parse_prompt_params_when_the_structure_is_valid() {
        let expected = "00000000-0000-0000-0000-000000000001";
        let params = serde_json::json!({
            "sessionId": &expected.to_string(),
            "prompt": [
                { "type": "text", "text": "Hello"}
            ]
        });

        let (session_id, prompt) =
            parse_prompt_params(Some(params)).expect("valid prompt params should parse");
        assert_eq!(
            session_id.0,
            Uuid::parse_str(expected).expect("expected ID to be a valid UUID")
        );

        assert_eq!(prompt, "Hello");
    }

    #[test]
    fn parse_prompt_params_rejects_unsupported_blocks() {
        let expected = "00000000-0000-0000-0000-000000000001";
        let params = serde_json::json!({
            "sessionId": &expected.to_string(),
            "prompt": [
                { "type": "image" }
            ]
        });

        parse_prompt_params(Some(params)).expect_err("unsupported blocks should not parse");
    }

    #[test]
    fn parse_prompt_params_rejects_malformed_parameters() {
        let params = serde_json::json!({
            "prompt": [
                { "type": "text", "text": "Hello" }
            ]
        });

        let error =
            parse_prompt_params(Some(params)).expect_err("malformed parameters should not parse");
        assert!(matches!(error, RequestError::InvalidParams))
    }

    #[test]
    fn parse_prompt_params_rejects_empty_prompt_array() {
        let expected = "00000000-0000-0000-0000-000000000001";
        let params = serde_json::json!({
            "sessionId": expected.to_string(),
            "prompt": []
        });

        let error =
            parse_prompt_params(Some(params)).expect_err("empty prompt arrays should not parse");
        assert!(matches!(error, RequestError::InvalidParams))
    }

    #[test]
    fn build_tool_requested_notification_serializes_to_acp() {
        let tool_call_id = "tool_call_id".to_string();
        let title = "Read src/main.rs".to_string();
        let name = "Read".to_string();
        let kind = ToolKind::Read;

        let session_id = "00000000-0000-0000-0000-000000000001".to_string();

        let notification =
            build_tool_requested_notification(&session_id, &tool_call_id, &title, &name, kind);

        assert_eq!(notification["params"]["sessionId"], session_id);
        assert_eq!(notification["params"]["update"]["toolCallId"], tool_call_id);
        assert_eq!(notification["params"]["update"]["title"], title);
        assert_eq!(notification["params"]["update"]["name"], name);
        assert_eq!(notification["params"]["update"]["kind"], "read");
        assert_eq!(notification["params"]["update"]["status"], "pending");
    }

    #[test]
    fn build_tool_update_serializes_to_acp() {
        let session_id = "00000000-0000-0000-0000-000000000001".to_string();
        let tool_call_id = "tool_call_id".to_string();
        let status = ToolCallStatus::InProgress;
        let content = [
            ReplyContent::TextContent {
                text: "Read src/main.rs".to_string(),
            },
            ReplyContent::TextContent {
                text: "Run bash".to_string(),
            },
        ];

        let notification = build_tool_update(&session_id, &tool_call_id, &status, &content);

        assert_eq!(notification["params"]["sessionId"], session_id);
        assert_eq!(
            notification["params"]["update"]["sessionUpdate"],
            "tool_call_update"
        );
        assert_eq!(notification["params"]["update"]["toolCallId"], tool_call_id);
        assert_eq!(notification["params"]["update"]["status"], "in_progress");
        assert_eq!(
            notification["params"]["update"]["content"][0]["type"],
            "content"
        );
        assert_eq!(
            notification["params"]["update"]["content"][0]["content"]["type"],
            "text"
        );
        assert_eq!(
            notification["params"]["update"]["content"][0]["content"]["text"],
            "Read src/main.rs"
        );
        assert_eq!(
            notification["params"]["update"]["content"][1]["type"],
            "content"
        );
        assert_eq!(
            notification["params"]["update"]["content"][1]["content"]["type"],
            "text"
        );
        assert_eq!(
            notification["params"]["update"]["content"][1]["content"]["text"],
            "Run bash"
        );
    }
}
