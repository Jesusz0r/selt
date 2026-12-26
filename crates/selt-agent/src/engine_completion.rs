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
            (?:(?:encontré\ el\ (?:problema|error)|i\ found\ the\ (?:problem|issue)|
                entendido|perfecto|listo|de\ acuerdo|ok|okay|got\ it|understood|sure|
                great)[.,:]?\s+)?
            (?:
                (?:ahora,?\s+|primero,?\s+|en\ seguida\ |enseguida\ )?voy\ a\s+
                    (?:revisar|investigar|comprobar|verificar|corregir|implementar|ejecutar|
                    probar|inspeccionar|analizar|buscar|arreglar|editar|actualizar|aplicar|
                    modificar|continuar|seguir|leer|abrir|crear|añadir|agregar)
              | (?:ahora,?\s+|primero,?\s+)arreglo
              | (?:ahora,?\s+|primero,?\s+)?(?:implemento|corrijo|aplico|edito|actualizo|modifico|
                    reviso|verifico|ejecuto|pruebo|inspecciono|analizo|busco|continúo|
                    continuo|sigo\ con|empiezo\ (?:a|con)|paso\ a\ (?:revisar|investigar|
                    comprobar|verificar|corregir|implementar|ejecutar|probar|inspeccionar|
                    analizar|buscar|arreglar|editar|actualizar|aplicar|modificar|leer|abrir|
                    crear|añadir|agregar)|procedo\ a)
              | (?:(?:now|first|next),?\s+)?(?:i['’]ll|i\ will|i['’]m\ going\ to|
                    i\ am\ going\ to|let\ me|going\ to)\s+
                    (?:check|review|investigate|verify|fix|implement|run|test|inspect|analyze|
                    look\ into|edit|update|apply|modify|continue|read|open|search|create|add|
                    start|proceed)
              | (?:(?:now|next),?\s+)?(?:i['’]m|i\ am)\s+(?:starting|proceeding|continuing|moving\ on)\s+
                    (?:with|to)
            )
            (?:[:]?\s+[^\n]*?)?[.\ …]*$",
        )
        .unwrap()
    });
    static QUALIFIER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)\b(si|pero|cuando|necesito|permiso|mañana|después|luego|confirm(?:a|as|e|es|ar)?|confírmame|prefieres|
            quieres\ que|if|but|when|need|permission|tomorrow|later|once|unless|confirm|
            would\ you\ like)\b",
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
    text.chars().count() <= 320
        && !text.contains("\n\n")
        && !text.contains("```")
        && !text.contains('?')
        && !text.contains('¿')
        && ANNOUNCEMENT.is_match(text)
        && !has_second_sentence(text)
        && !QUALIFIER.is_match(text)
        && !WORDING.is_match(prompt)
        && !prompt.contains(text.trim_end_matches('.'))
}

/// True when `text` contains a `. ` sentence boundary beyond an optional short lead-in
/// separator (e.g. `Listo. Procedo a ...` is one announcement, while
/// `Voy a revisar el código. Ya pasó la prueba.` is two sentences).
fn has_second_sentence(text: &str) -> bool {
    const LEAD_INS: [&str; 14] = [
        "encontré el problema",
        "encontré el error",
        "i found the problem",
        "i found the issue",
        "entendido",
        "perfecto",
        "listo",
        "de acuerdo",
        "ok",
        "okay",
        "got it",
        "understood",
        "sure",
        "great",
    ];
    let bytes = text.as_bytes();
    let mut first_idx: Option<usize> = None;
    let mut count = 0usize;
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if (bytes[i] == b'.' || bytes[i] == b'!') && (bytes[i + 1] == b' ' || bytes[i + 1] == b'\t')
        {
            count += 1;
            if first_idx.is_none() {
                first_idx = Some(i);
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    if count == 0 {
        return false;
    }
    if count > 1 {
        return true;
    }
    let idx = first_idx.unwrap_or(text.len());
    let prefix = text[..idx].trim().to_lowercase();
    !LEAD_INS.contains(&prefix.as_str())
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

    #[test]
    fn narrated_intent_spanish_and_english_announcements_are_detected() {
        for text in [
            "Perfecto, ahora implemento el fix en `src/foo.rs`.",
            "Ahora paso a actualizar los tests y verificar.",
            "Let me inspect `src/main.rs` and run tests.",
            "Listo. Procedo a editar `engine.rs`.",
            "Voy a editar `src/main.rs` y ejecuto las pruebas.",
            "Ahora voy a revisar el componente.",
            "empiezo a revisar el código",
            "Now, I'll fix the bug in `a.b`.",
            "I'm starting with the failing test in `main.rs`.",
        ] {
            assert!(intent_only("fix this", text), "{text}");
        }
    }

    #[test]
    fn narrated_intent_rejects_questions_confirmations_summaries_and_blocks() {
        for text in [
            "Voy a revisar el código, ¿quieres que lo haga?",
            "¿Seguimos con el fix?",
            "Voy a revisar el código si me confirmas.",
            "I will check the code, would you like me to proceed?",
            "Ya terminé la tarea y pasaron todas las pruebas.",
            "Voy a revisar el código. Ya pasó la prueba.",
            "Encontré un error en main.rs. Voy a revisar el código.",
            "Voy a revisar el código.\n\n```\nfn main() {}\n```",
            "```\nVoy a revisar el código.\n```",
            "Prefieres que revise el código ahora?",
        ] {
            assert!(!intent_only("fix this", text), "{text}");
        }
        // Multi-paragraph replies are never a single narrated announcement.
        assert!(!intent_only(
            "fix this",
            "Voy a revisar el código.\n\nEmpiezo ahora."
        ));
    }

    #[test]
    fn narrated_intent_rejects_false_positive_announcements() {
        for text in [
            "Arreglo aplicado en `src/foo.rs`.",
            "Paso a paso: actualicé `src/foo.rs` y pasaron todos los tests.",
            "Sigo viendo el mismo error en `src/foo.rs`.",
            "Sigo sin poder reproducir el bug.",
            "Starting with version 2.0, the API returns JSON.",
            "Moving on to the results: all 12 tests passed.",
            "Voy a revisar el código! Ya pasó la prueba.",
            "Voy a revisar el código, confírmame.",
        ] {
            assert!(!intent_only("fix this", text), "{text}");
        }
        for text in [
            "Ahora, voy a revisar `src/foo.rs`.",
            "I'm starting with `src/foo.rs`.",
        ] {
            assert!(intent_only("fix this", text), "{text}");
        }
    }
}
