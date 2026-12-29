//! Shared Plan Board Markdown heading and task-list line parser
//! (`v0.1.80:shared/plan-task.ts`).

pub const MAX_BOARD_NOTE_TOPIC_CHARS: usize = 80;
pub const MAX_BOARD_NOTE_BODY_CHARS: usize = 16_000;
pub const MAX_TASK_INVARIANTS: usize = 8;
pub const MAX_TASK_INVARIANT_CHARS: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanListEntry {
    pub body: String,
    pub checked: bool,
}

fn is_plan_heading(line: &str) -> bool {
    let trimmed = line.trim();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    let rest = if hashes > 0 && hashes <= 6 {
        let after = &trimmed[hashes..];
        if !after.starts_with([' ', '\t']) {
            return false;
        }
        after.trim_start_matches([' ', '\t'])
    } else if hashes == 0 {
        trimmed
    } else {
        return false;
    };
    if !rest
        .as_bytes()
        .get(..4)
        .is_some_and(|head| head.eq_ignore_ascii_case(b"plan"))
    {
        return false;
    }
    let tail = &rest[4..];
    tail.is_empty() || tail.trim_start_matches([' ', '\t']).starts_with(':')
}

pub fn plan_heading_index(lines: &[&str]) -> Option<usize> {
    lines.iter().position(|raw| is_plan_heading(raw))
}

pub fn parse_plan_task_body(line: &str) -> Option<PlanListEntry> {
    let trimmed = line.trim();
    let after_marker = if let Some(rest) = trimmed
        .strip_prefix('-')
        .or_else(|| trimmed.strip_prefix('*'))
        .or_else(|| trimmed.strip_prefix('+'))
    {
        if !rest.starts_with([' ', '\t']) {
            return None;
        }
        rest.trim_start_matches([' ', '\t'])
    } else {
        let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        let after_digits = &trimmed[digits..];
        let rest = after_digits
            .strip_prefix('.')
            .or_else(|| after_digits.strip_prefix(')'))?;
        if !rest.starts_with([' ', '\t']) {
            return None;
        }
        rest.trim_start_matches([' ', '\t'])
    };

    let (checked, body_raw) = if let Some(rest) = after_marker.strip_prefix("[ ]") {
        (false, rest.trim_start_matches([' ', '\t']))
    } else if let Some(rest) = after_marker
        .strip_prefix("[x]")
        .or_else(|| after_marker.strip_prefix("[X]"))
    {
        (true, rest.trim_start_matches([' ', '\t']))
    } else {
        (false, after_marker)
    };

    let body = body_raw.trim();
    if body.is_empty() {
        return None;
    }
    Some(PlanListEntry {
        body: body.to_string(),
        checked,
    })
}

pub fn plan_list_entries(text: &str, max: usize) -> Vec<PlanListEntry> {
    let lines: Vec<&str> = text.split('\n').collect();
    let Some(heading) = plan_heading_index(&lines) else {
        return Vec::new();
    };
    let mut tasks = Vec::new();
    let mut started = false;
    for raw in &lines[heading + 1..] {
        if raw.trim().is_empty() {
            if started {
                break;
            }
            continue;
        }
        let Some(entry) = parse_plan_task_body(raw) else {
            if started {
                break;
            }
            continue;
        };
        started = true;
        tasks.push(entry);
        if tasks.len() >= max {
            break;
        }
    }
    tasks
}

pub fn plan_list_present(text: &str) -> bool {
    !plan_list_entries(text, 1).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_heading_parser_handles_multibyte_utf8_across_byte_4() {
        let md = "\
# Intro
- 3–5 bullet thesis points
┌──────────────────┐
├──────────────────┤
└──────────────────┘
## — título
### ┌─box

## Plan
- [ ] First task
- [x] Done task
";
        let entries = plan_list_entries(md, 10);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].body, "First task");
        assert!(!entries[0].checked);
        assert_eq!(entries[1].body, "Done task");
        assert!(entries[1].checked);

        let table_only = "\
┌──────────────────────────────┬──────────┐
│ Característica               │ Boutique │
├──────────────────────────────┼──────────┤
│ Precio mensual               │     $299 │
└──────────────────────────────┴──────────┘
";
        assert!(!plan_list_present(table_only));
    }
}
