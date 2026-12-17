//! Narrow recovery for text-only attempts, never for tool calls or server continuations.
use std::sync::LazyLock;

use regex::Regex;

use crate::host::visible_assistant_text;
use crate::protocol::wire::{ModelResponse, StopReason};

pub(crate) fn is_stream_interrupted(response: &ModelResponse) -> bool {
    matches!(
        response.stop_reason,
        StopReason::Other(ref s) if s == "stream_interrupted"
    )
}

pub(crate) fn incomplete_attempt(
    response: &ModelResponse,
    prompt: &str,
    plan_mode: bool,
) -> Option<(&'static str, String)> {
    if is_stream_interrupted(response) {
        return Some((
            "stream-interrupted",
            visible_assistant_text(&response.blocks),
        ));
    }
    if !matches!(
        response.stop_reason,
        StopReason::EndTurn | StopReason::MaxTokens
    ) || !response
        .blocks
        .iter()
        .all(|block| match block.get("type").and_then(|v| v.as_str()) {
            Some("text") => block["text"].is_string(),
            Some("thinking" | "reasoning" | "redacted_thinking") => true,
            _ => false,
        })
    {
        return None;
    }
    let text = visible_assistant_text(&response.blocks);
    if text.trim().is_empty() {
        return Some(("empty-response", text));
    }
    if !plan_mode && response.stop_reason == StopReason::EndTurn && intent_only(prompt, text.trim())
    {
        return Some(("intent-only", text));
    }
    None
}

// Match a whole, short first-person work announcement, not a future-tense substring.
fn intent_only(prompt: &str, text: &str) -> bool {
    static ANNOUNCEMENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)^
            (?:(?:encontré\ el\ (?:problema|error)|i\ found\ the\ problem)\.\s+)?
            (?:
                (?:ahora\ |primero\ )?voy\ a\ (?:revisar|investigar|comprobar|verificar|corregir|
                    implementar|ejecutar|probar|inspeccionar|analizar|buscar|arreglar)
              | (?:i['’]ll|i\ will|i['’]m\ going\ to)\ (?:check|review|investigate|verify|fix|
                    implement|run|test|inspect|analyze|look\ into)
            )
            (?:\ [\p{L}\p{N}_/\ -]+)?[.\ …]*$",
        )
        .unwrap()
    });
    static QUALIFIER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)\b(si|pero|cuando|necesito|permiso|mañana|después|luego|if|but|when|
            need|permission|tomorrow|later|once|unless)\b",
        )
        .unwrap()
    });
    static WORDING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)\b(traduce|traducir|traducción|repite|responde|di|frase|plan|translate|
            repeat|say|reply|sentence|wording|respond)\b",
        )
        .unwrap()
    });
    text.len() <= 180
        && ANNOUNCEMENT.is_match(text)
        && !QUALIFIER.is_match(text)
        && !WORDING.is_match(prompt)
        && !prompt.contains(text.trim_end_matches('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announcements_are_not_results_questions_or_requested_wording() {
        assert!(intent_only(
            "depura esto",
            "Encontré el problema. Voy a revisar el componente responsable."
        ));
        assert!(intent_only("debug this", "I’ll inspect the code."));
        for text in [
            "¿Voy a revisar el código?",
            "Voy a revisar si me autorizas.",
            "I'll check once you approve.",
            "Voy a revisar el código. Ya pasó la prueba.",
            "Encontré un error en main.rs. Voy a revisar el código.",
            "I will run the tests tomorrow.",
        ] {
            assert!(!intent_only("debug", text), "{text}");
        }
        assert!(!intent_only("Translate this", "Voy a revisar el código."));
        assert!(!intent_only(
            "¿Cuál es tu plan?",
            "Voy a revisar el código."
        ));
    }
}
