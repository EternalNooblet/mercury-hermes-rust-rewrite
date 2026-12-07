//! Keep the line cursor on a skill page aligned with the text delivered to the model.
use crate::settings::ProfileSettings;
use serde_json::{Value, json};

pub(super) fn bound(result: String, settings: &ProfileSettings) -> String {
    let bounded = settings.bound_tool_result(result.clone());
    if bounded == result {
        return result;
    }
    let Ok(page) = serde_json::from_str::<Value>(&result) else {
        return bounded;
    };
    let (Some(content), Some(count), Some(total)) = (
        page["content"].as_str(),
        page["lines_returned"].as_u64(),
        page["total_lines"].as_u64(),
    ) else {
        return bounded;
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
    let (mut low, mut high) = (0, max);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if render(mid).len() <= settings.tool_output_bytes {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    if low == 0 && count > 0 {
        return json!({"error":format!("Skill line {offset} exceeds the configured output limit")})
            .to_string();
    }
    render(low)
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
