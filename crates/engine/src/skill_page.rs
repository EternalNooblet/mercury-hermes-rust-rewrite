//! Keep the line cursor on a skill page aligned with the text delivered to the model.
use crate::settings::ProfileSettings;
use serde_json::{Value, json};

/// File reads already apply their cursor and byte limits in the file tool itself.
pub(super) fn bound_tool(name: &str, result: String, settings: &ProfileSettings) -> String {
    match name {
        "read_file" => result,
        "skill_view" => bound(result, settings),
        _ => settings.bound_tool_result(result),
    }
}

fn bound(result: String, settings: &ProfileSettings) -> String {
    let Ok(page) = serde_json::from_str::<Value>(&result) else {
        return settings.bound_tool_result(result);
    };
    if result.len() <= settings.tool_output_bytes && settings.within_limits(&page) {
        return result;
    }
    let (Some(content), Some(count), Some(total)) = (
        page["content"].as_str(),
        page["lines_returned"].as_u64(),
        page["total_lines"].as_u64(),
    ) else {
        return settings.bound_tool_result(result);
    };
    let offset = page["offset"].as_u64().unwrap_or_else(|| {
        page["next_offset"]
            .as_u64()
            .unwrap_or(total.saturating_add(1))
            .saturating_sub(count)
    });
    let numbered = page["offset"].is_number() && content.ends_with('\n');
    let lines: Vec<_> = content.split('\n').take(count as usize).collect();
    let max = lines
        .iter()
        .take(settings.tool_output_lines)
        .take_while(|line| line.chars().count() <= settings.tool_output_line_length)
        .count();
    // Optional descriptions, file inventories and usage metadata can themselves
    // consume the budget. A compact page still identifies the next read.
    let render = |n: usize| {
        let mut text = lines[..n].join("\n");
        if numbered && n > 0 {
            text.push('\n');
        }
        let after = offset.saturating_add(n as u64);
        let more = after <= total;
        json!({"content":text,"offset":offset,"total_lines":total,"lines_returned":n,
               "next_offset":more.then_some(after),"truncated":more})
        .to_string()
    };
    // At the last line next_offset becomes null, so the final envelope can be
    // smaller than the preceding one. Check it before searching partial pages.
    let largest = render(max);
    if (max != 0 || count == 0) && largest.len() <= settings.tool_output_bytes {
        return largest;
    }
    let partial: Vec<_> = (1..max).collect();
    let fitting = partial.partition_point(|&n| render(n).len() <= settings.tool_output_bytes);
    if let Some(&n) = partial[..fitting].last() {
        return render(n);
    }
    json!({"error":format!("Skill line {offset} exceeds the configured output limit")}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        managed_skills::{FileEdit, Operation, SkillAction, Store},
        tools,
    };
    #[test]
    fn every_skill_source_can_page_through_the_delivered_lines() {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let skill = workspace.path().join("skills/demo");
        std::fs::create_dir_all(&skill).unwrap();
        let content = format!(
            "---\nname: demo\ndescription: Example\n---\n{}\n{}\n\nlast\n",
            "界\"".repeat(60),
            "\\".repeat(160)
        );
        std::fs::write(skill.join("SKILL.md"), &content).unwrap();
        let store = Store::new(profile.path());
        let proposal = store
            .propose(vec![Operation {
                name: "demo".into(),
                action: SkillAction::Create,
                expected_revision: None,
                files: vec![FileEdit::Put {
                    path: "SKILL.md".into(),
                    content: content.clone(),
                }],
            }])
            .unwrap();
        store
            .resolve(&proposal.id, &proposal.revision, true)
            .unwrap();
        crate::skill_catalog::put_documents(
            profile.path(),
            "custom/",
            vec![("custom/demo".into(), content.clone())],
        )
        .unwrap();
        let settings = ProfileSettings {
            tool_output_lines: 4,
            tool_output_bytes: 512,
            tool_output_line_length: 512,
            ..Default::default()
        };
        let mut context = tools::Context::new(workspace.path()).unwrap();
        context.configure(&settings);
        for name in ["managed:demo", "catalog:custom/demo", "demo"] {
            let mut received = Vec::new();
            let mut offset = 1;
            loop {
                let args = json!({"name":name,"offset":offset,"limit":10});
                let mut page = crate::merge_skills(
                    profile.path(),
                    "skill_view",
                    &args,
                    tools::invoke("skill_view", &args, &context),
                )
                .unwrap();
                crate::record_skill_read(profile.path(), &mut page).unwrap();
                let encoded = bound(page.to_string(), &settings);
                assert!(encoded.len() <= 512);
                let page: Value = serde_json::from_str(&encoded).unwrap();
                let count = page["lines_returned"].as_u64().unwrap();
                assert!((1..=4).contains(&count));
                for line in page["content"]
                    .as_str()
                    .unwrap()
                    .split('\n')
                    .take(count as usize)
                {
                    let line = if name.starts_with("catalog:") {
                        line
                    } else {
                        line.split_once('|').unwrap().1
                    };
                    received.push(line.to_owned());
                }
                let Some(next) = page["next_offset"].as_u64() else {
                    break;
                };
                assert_eq!(next, offset + count);
                offset = next;
            }
            assert_eq!(received, content.lines().collect::<Vec<_>>(), "{name}");
        }
    }

    #[test]
    fn compact_pages_fit_the_exact_wire_budget_and_keep_source_newlines() {
        let prefix = "p".repeat(448);
        for (explicit_offset, content, lines) in [
            (true, "a\n界\n\"\n", vec!["a\n", "a\n界\n", "a\n界\n\"\n"]),
            (true, "a\n界\n\"", vec!["a", "a\n界", "a\n界\n\""]),
            (false, "a\n界\n", vec!["a", "a\n界", "a\n界\n"]),
        ] {
            let mut page = json!({"content":format!("{prefix}{content}"),"lines_returned":3,"total_lines":3,
                "description":"metadata".repeat(80)});
            if explicit_offset {
                page["offset"] = json!(1);
            }
            let candidates: Vec<_> = lines
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    let n = i + 1;
                    json!({"content":format!("{prefix}{text}"),"offset":1,"lines_returned":n,"total_lines":3,
                    "next_offset":(n < 3).then_some(n + 1),"truncated":n < 3})
                    .to_string()
                })
                .collect();
            let maximum = candidates.iter().map(String::len).max().unwrap();
            for limit in 1..=3 {
                for bytes in 512..=maximum + 1 {
                    let settings = ProfileSettings {
                        tool_output_bytes: bytes,
                        tool_output_lines: limit,
                        ..Default::default()
                    };
                    let result = bound_tool("skill_view", page.to_string(), &settings);
                    match candidates[..limit].iter().rev().find(|c| c.len() <= bytes) {
                        Some(expected) => assert_eq!(&result, expected),
                        None => assert!(
                            serde_json::from_str::<Value>(&result).unwrap()["error"].is_string()
                        ),
                    }
                }
            }
        }
    }

    #[test]
    fn the_final_page_can_fit_when_its_previous_continuation_does_not() {
        let offset = 1_000_000_000u64;
        let total = offset + 2;
        let text = "x".repeat(448);
        let complete = json!({"content":format!("{text}\n\n\n"),"offset":offset,"total_lines":total,
            "lines_returned":3,"next_offset":null,"truncated":false});
        let partial = json!({"content":format!("{text}\n\n"),"offset":offset,"total_lines":total,
            "lines_returned":2,"next_offset":total,"truncated":true});
        let budget = complete.to_string().len();
        assert!(partial.to_string().len() > budget);
        let mut source = complete.clone();
        source["description"] = json!("x".repeat(500));
        let settings = ProfileSettings {
            tool_output_bytes: budget,
            ..Default::default()
        };
        assert_eq!(
            bound_tool("skill_view", source.to_string(), &settings),
            complete.to_string()
        );
    }

    #[test]
    fn empty_skill_pages_keep_the_cursor_and_file_reads_keep_their_own_envelope() {
        let settings = ProfileSettings {
            tool_output_bytes: 512,
            tool_output_lines: 1,
            ..Default::default()
        };
        let empty = json!({"offset":4,"total_lines":3,"lines_returned":0,"content":"\n","extra":"x".repeat(512)});
        let page: Value =
            serde_json::from_str(&bound_tool("skill_view", empty.to_string(), &settings)).unwrap();
        assert_eq!(
            page,
            json!({"content":"","offset":4,"total_lines":3,"lines_returned":0,
            "next_offset":null,"truncated":false})
        );
        let read = json!({"content":format!("1|{}\n2|beta\n", "alpha".repeat(18)),
            "offset":1,"next_offset":3}).to_string();
        assert_eq!(bound_tool("read_file", read.clone(), &settings), read);
        let other: Value = serde_json::from_str(&bound_tool("other", read, &settings)).unwrap();
        let text = other["content"].as_str().unwrap();
        assert!(text.contains("omitted") && text.ends_with("2|beta\n"), "{text}");
        assert!(!text.contains("alpha"));
        assert_eq!(other["next_offset"], 3);
    }

    #[test]
    fn an_oversized_first_line_cannot_return_an_empty_successful_page() {
        let settings = ProfileSettings {
            tool_output_line_length: 32,
            ..Default::default()
        };
        let source = json!({"offset":5,"content":format!("{}\n", "x".repeat(33)),"total_lines":5,"lines_returned":1});
        let result = bound_tool("skill_view", source.to_string(), &settings);
        let page: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(
            page["error"],
            "Skill line 5 exceeds the configured output limit"
        );
    }

    #[test]
    fn refuses_a_single_unrepresentable_line() {
        let settings = ProfileSettings {
            tool_output_bytes: 512,
            ..Default::default()
        };
        let page = json!({"content":"界".repeat(200),"offset":3,"total_lines":4,"lines_returned":1,"next_offset":4});
        let result: Value = serde_json::from_str(&bound(page.to_string(), &settings)).unwrap();
        assert!(result["error"].as_str().unwrap().contains("line 3"));
        assert!(result["next_offset"].is_null());
    }
}
