//! Meeting recipes: a saved note format a finished meeting's notes follow,
//! in place of the plain title-and-summary. A recipe says which sections the
//! note has — action items and decisions, any sections of its own, and a
//! follow-up email draft — and holds free-form instructions the notes writer
//! must obey. With `meetings.memory` on, the titles and summaries of recent
//! meetings ride along as context, so a note can carry decisions forward.
//!
//! The recipe's note is one call over a bounded excerpt, exactly like the
//! summary: the writer answers in Markdown with one `## ` section per part,
//! and [`parse`] turns that into a [`StructuredNotes`] that the notes block
//! renders after the summary. Nothing here runs when no recipe is selected:
//! `meetings.recipe` is `None`, and meetings keep their two-sentence summary.

use std::path::Path;
use std::time::{Duration, Instant};

use color_eyre::eyre::eyre;
use serde::{Deserialize, Serialize};

use super::generator::GenerationError;
use super::{Labels, MeetingCalendar, MeetingSource, TranscriptEntry};
use crate::app_settings::MeetingRecipe;

/// One custom section of a recipe's note, as the writer wrote it.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct NoteSection {
    pub title: String,
    pub body: String,
}

/// The parts of a note a recipe asked for, parsed from the writer's Markdown.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct StructuredNotes {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub action_items: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<NoteSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up_email: Option<String>,
}

impl StructuredNotes {
    /// Whether the writer produced anything a note would show.
    pub fn is_empty(&self) -> bool {
        self.action_items.is_empty()
            && self.decisions.is_empty()
            && self.sections.iter().all(|section| section.body.is_empty())
            && self.follow_up_email.is_none()
    }
}

/// One recent meeting, as memory context for a recipe's note.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecentMeeting {
    pub title: String,
    pub summary: String,
}

/// How much memory rides along: enough to carry decisions without the
/// prompt growing unbounded.
pub(crate) const MEMORY_MEETINGS: usize = 3;
const MEMORY_TITLE_CHARS: usize = 120;
const MEMORY_SUMMARY_CHARS: usize = 300;

/// The note's Markdown parts, in the order the notes block renders them.
const SECTION_SUMMARY: &str = "Summary";
const SECTION_ACTIONS: &str = "Action items";
const SECTION_DECISIONS: &str = "Decisions";
const SECTION_EMAIL: &str = "Follow-up email";
const EMAIL_SUBJECT: &str = "Subject:";

/// One recipe call gets the same budget a summary call does.
pub(crate) const RECIPE_DEADLINE: Duration = Duration::from_secs(90);
const RECIPE_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// What the notes writer is told a recipe's note must look like. The same
/// transcript conventions as the summary instructions, plus the exact
/// sections and the rule that the note stays in the transcript's language.
fn recipe_instructions(recipe: &MeetingRecipe) -> String {
    let mut instructions = String::from(
        "You write structured meeting notes. Each line starts with a timestamp and a \
         speaker label: You is the person who recorded the meeting, and Them is one or \
         more other participants. A long meeting is excerpted, and […] marks skipped \
         parts. Use only what the transcript says; never invent names, dates, or \
         numbers. Write the note in the language spoken in the transcript, even though \
         these instructions are in English; never translate it.",
    );
    instructions.push_str("\n\nAnswer in Markdown, with these sections in this order, \
                          each starting with its own `## ` heading line:");
    instructions.push_str("\n\n## Summary\nTwo to four short sentences on the main \
                           topics and outcomes.");
    if recipe.action_items {
        instructions.push_str("\n\n## Action items\nA `- ` bullet list. Start each bullet \
                               with who owns it when the transcript names someone; say \
                               what they agreed to do. No bullet when nothing was agreed.");
    }
    if recipe.decisions {
        instructions.push_str("\n\n## Decisions\nA `- ` bullet list of what was decided. \
                               No bullet when nothing was decided.");
    }
    for section in &recipe.sections {
        let title = section.trim().trim_start_matches('#').trim();
        if !title.is_empty() {
            instructions.push_str(&format!("\n\n## {title}\nA short paragraph or `- ` \
                                             bullet list, as fits the content."));
        }
    }
    if recipe.follow_up_email {
        instructions.push_str("\n\n## Follow-up email\nA `Subject:` line, then a short \
                               draft addressed to the other participants.");
    }
    if !recipe.instructions.trim().is_empty() {
        instructions.push_str("\n\nThe note must also obey these instructions from the \
                                person who chose this recipe:\n");
        instructions.push_str(recipe.instructions.trim());
    }
    instructions
}

/// The memory preamble: recent meetings' titles and summaries, ahead of the
/// transcript, so the note can carry earlier decisions forward.
pub(crate) fn memory_preamble(recent: &[RecentMeeting]) -> String {
    if recent.is_empty() {
        return String::new();
    }
    let mut preamble = String::from("Recent meetings:\n");
    for meeting in recent.iter().take(MEMORY_MEETINGS) {
        let title = meeting.title.trim();
        let summary = meeting.summary.trim();
        if title.is_empty() && summary.is_empty() {
            continue;
        }
        let title: String = title.chars().take(MEMORY_TITLE_CHARS).collect();
        preamble.push_str(&format!("- {title}"));
        if !summary.is_empty() {
            let summary: String = summary.chars().take(MEMORY_SUMMARY_CHARS).collect();
            preamble.push_str(&format!(" — {summary}"));
        }
        preamble.push('\n');
    }
    preamble.push('\n');
    preamble
}

/// The titles and summaries of recent finished meetings, read from the
/// meeting root, newest first, skipping the meeting being noted. Best effort:
/// a meeting that cannot be read is skipped, not a failure.
pub(crate) fn recent_meetings(root: &Path, exclude_id: &str) -> Vec<RecentMeeting> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut recent: Vec<(u64, RecentMeeting)> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let id = entry.file_name().into_string().ok()?;
            if id == exclude_id {
                return None;
            }
            let manifest = super::read_manifest(&entry.path()).ok()?;
            let notes = manifest.notes.as_ref()?;
            if manifest.status != super::MeetingStatus::Complete {
                return None;
            }
            let title = super::notes::display_title(&manifest);
            let summary = notes.summary.clone();
            if title.trim().is_empty() && summary.trim().is_empty() {
                return None;
            }
            Some((manifest.created_at_ms, RecentMeeting { title, summary }))
        })
        .collect();
    recent.sort_by(|left, right| right.0.cmp(&left.0));
    recent
        .into_iter()
        .take(MEMORY_MEETINGS)
        .map(|(_, meeting)| meeting)
        .collect()
}

/// [`generate`] over a recipe: one call, over a bounded excerpt, with the
/// calendar event, the vocabulary, and any recent meetings ahead of the
/// transcript. A transcript with no speech writes no note.
pub(crate) fn generate(
    recipe: &MeetingRecipe,
    recent: &[RecentMeeting],
    entries: &[TranscriptEntry],
    labels: Labels<'_>,
    calendar: Option<&MeetingCalendar>,
    terms: &[String],
    max_chars: usize,
    deadline: Instant,
    mut generate: impl FnMut(&str, &str, Duration) -> Result<String, GenerationError>,
) -> color_eyre::Result<Option<StructuredNotes>> {
    let preamble = format!(
        "{}{}{}",
        super::chapters::vocabulary_line(terms),
        super::notes::calendar_preamble(calendar),
        memory_preamble(recent),
    );
    let mut max_chars = max_chars.saturating_sub(preamble.len()).max(1);
    let mut calls = 0;
    loop {
        let excerpt = super::notes::excerpt(entries, labels, max_chars);
        if excerpt.text.is_empty() {
            return Ok(None);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(eyre!("the notes writer did not finish in time"));
        }
        calls += 1;
        let prompt = format!("{preamble}Meeting transcript:\n\n{}", excerpt.text);
        let answer = generate(
            &recipe_instructions(recipe),
            &prompt,
            remaining.min(RECIPE_CALL_TIMEOUT),
        );
        match answer {
            Ok(text) => return Ok(Some(parse(&text))),
            Err(GenerationError::ContextWindow) if calls == 1 => max_chars /= 2,
            Err(error) => return Err(eyre!("{error}")),
        }
    }
}

/// Runs [`generate`] with the writer handed to it, over the meetings root's
/// recent memory. Returns the note and the recipe's name, or `(None, None)`
/// when no recipe is selected.
pub(crate) fn generate_with_writer(
    recipe: Option<&MeetingRecipe>,
    memory: bool,
    root: &Path,
    meeting_id: &str,
    entries: &[TranscriptEntry],
    labels: Labels<'_>,
    calendar: Option<&MeetingCalendar>,
    terms: &[String],
    context_tokens: usize,
    deadline: Instant,
    mut generate: impl FnMut(&str, &str, Duration) -> Result<String, GenerationError>,
) -> color_eyre::Result<(Option<StructuredNotes>, Option<String>)> {
    let Some(recipe) = recipe else {
        return Ok((None, None));
    };
    let recent = if memory {
        recent_meetings(root, meeting_id)
    } else {
        Vec::new()
    };
    let note = generate(
        recipe,
        &recent,
        entries,
        labels,
        calendar,
        terms,
        super::notes::excerpt_budget(context_tokens, super::notes::FINAL_EXCERPT_CHARS),
        deadline,
        &mut generate,
    )?;
    Ok((note, Some(recipe.name.clone())))
}

/// Parses the writer's Markdown into the parts the notes block renders.
/// Tolerant by design: a heading it does not know becomes a custom section, a
/// note with no headings at all keeps its text under one, and nothing the
/// writer was not asked for is dropped.
pub(crate) fn parse(text: &str) -> StructuredNotes {
    let mut notes = StructuredNotes::default();
    let mut sections: Vec<NoteSection> = Vec::new();
    let mut heading: Option<String> = None;
    let mut body: Vec<&str> = Vec::new();

    let mut flush = |heading: &mut Option<String>, body: &mut Vec<&str>| {
        if let Some(title) = heading.take() {
            let joined = body.join("\n");
            body.clear();
            match title.as_str() {
                SECTION_ACTIONS => notes.action_items = bullets(&joined),
                SECTION_DECISIONS => notes.decisions = bullets(&joined),
                SECTION_EMAIL => {
                    let mut lines = joined.trim().lines();
                    let subject = lines.next().unwrap_or_default();
                    let subject = subject
                        .strip_prefix(EMAIL_SUBJECT)
                        .map(str::trim)
                        .filter(|subject| !subject.is_empty());
                    let rest: Vec<&str> = lines.map(str::trim).collect();
                    let mut email = String::new();
                    if let Some(subject) = subject {
                        email.push_str(&format!("{EMAIL_SUBJECT} {subject}\n\n"));
                    }
                    email.push_str(&rest.join("\n"));
                    let email = email.trim();
                    if !email.is_empty() {
                        notes.follow_up_email = Some(email.to_owned());
                    } else {
                        notes.sections.push(NoteSection {
                            title: SECTION_EMAIL.into(),
                            body: String::new(),
                        });
                    }
                }
                _ => sections.push(NoteSection {
                    title,
                    body: joined.trim().to_owned(),
                }),
            }
        } else {
            body.clear();
        }
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(title) = trimmed.strip_prefix('#') {
            let title = title.trim_start_matches('#').trim();
            if !title.is_empty() {
                flush(&mut heading, &mut body);
                let title: String = title.chars().take(80).collect();
                let title = match title.to_lowercase().as_str() {
                    "summary" => SECTION_SUMMARY.to_owned(),
                    "action items" | "action item" | "actions" | "next steps" => {
                        SECTION_ACTIONS.to_owned()
                    }
                    "decisions" | "decision" => SECTION_DECISIONS.to_owned(),
                    "follow-up email" | "follow up email" | "followup email" | "email" => {
                        SECTION_EMAIL.to_owned()
                    }
                    _ => title,
                };
                heading = Some(title);
                continue;
            }
        }
        body.push(trimmed);
    }
    flush(&mut heading, &mut body);

    if sections.iter().any(|section| section.title == SECTION_SUMMARY) {
        sections.retain(|section| section.title != SECTION_SUMMARY);
    }
    // A writer that ignored the contract still gets its note kept, under one
    // section, rather than thrown away.
    if notes.is_empty() && sections.is_empty() && !text.trim().is_empty() {
        let kept: String = text.trim().chars().take(2_000).collect();
        sections.push(NoteSection {
            title: "Notes".into(),
            body: kept,
        });
    }
    notes.sections = sections;
    notes
}

/// The `- ` bullets of a section, trimmed, without empties.
fn bullets(body: &str) -> Vec<String> {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.trim_start_matches(['-', '*', '•'])
                .trim()
                .trim_start_matches('[')
                .to_owned()
        })
        .map(|line| line.trim_end_matches(']').to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(action_items: bool, decisions: bool, follow_up_email: bool) -> MeetingRecipe {
        MeetingRecipe {
            id: 1,
            name: "General".into(),
            description: String::new(),
            instructions: "Keep it terse.".into(),
            sections: vec!["Open questions".into()],
            action_items,
            decisions,
            follow_up_email,
        }
    }

    /// The instructions name every section the recipe asks for, and none it
    /// does not, so the writer's contract is the recipe's own.
    #[test]
    fn instructions_follow_the_recipe() {
        let all = recipe_instructions(&recipe(true, true, true));
        assert!(all.contains("## Summary"));
        assert!(all.contains("## Action items"));
        assert!(all.contains("## Decisions"));
        assert!(all.contains("## Open questions"));
        assert!(all.contains("## Follow-up email"));
        assert!(all.contains("Keep it terse."));
        let none = recipe_instructions(&recipe(false, false, false));
        assert!(!none.contains("## Action items"));
        assert!(!none.contains("## Follow-up email"));
    }

    /// A note with every section parses into its parts, in order.
    #[test]
    fn parses_every_section() {
        let note = parse(
            "## Summary\nDiscussed the launch.\n\n## Action items\n- Priya to send the \
             deck\n- I will check the numbers\n\n## Decisions\n- Ship on Friday\n\n## Open \
             questions\nWho owns the follow-up?\n\n## Follow-up email\nSubject: Launch \
             next steps\nThanks all — deck attached.",
        );
        assert_eq!(
            note.action_items,
            vec!["Priya to send the deck".to_owned(), "I will check the numbers".to_owned()]
        );
        assert_eq!(note.decisions, vec!["Ship on Friday".to_owned()]);
        assert_eq!(note.sections.len(), 1);
        assert_eq!(note.sections[0].title, "Open questions");
        assert_eq!(note.sections[0].body, "Who owns the follow-up?");
        assert_eq!(
            note.follow_up_email.as_deref(),
            Some("Subject: Launch next steps\n\nThanks all — deck attached.")
        );
    }

    /// Headings the contract did not name still become sections, and bullets
    /// survive `* ` and `• ` markers.
    #[test]
    fn parses_what_the_writer_actually_wrote() {
        let note = parse("## Actions\n• a thing\n* another\n\n## Anything else\nWhatever");
        assert_eq!(note.action_items, vec!["a thing".to_owned(), "another".to_owned()]);
        assert_eq!(note.sections[0].title, "Anything else");
        assert_eq!(note.sections[0].body, "Whatever");
    }

    /// A note with no headings keeps its text under one section instead of
    /// being thrown away.
    #[test]
    fn a_note_without_headings_is_kept() {
        let note = parse("The meeting covered the launch and nothing was decided.");
        assert!(note.action_items.is_empty());
        assert_eq!(note.sections.len(), 1);
        assert_eq!(note.sections[0].title, "Notes");
        assert!(note.sections[0].body.contains("launch"));
    }

    /// An empty answer stays empty.
    #[test]
    fn an_empty_answer_stays_empty() {
        assert!(parse("").is_empty());
        assert!(parse("## Summary\n\n## Action items\n").is_empty());
    }

    /// Memory lists recent meetings in the preamble, and an empty list
    /// leaves it out entirely.
    #[test]
    fn memory_lists_recent_meetings() {
        let preamble = memory_preamble(&[RecentMeeting {
            title: "Launch review".into(),
            summary: "Decided to ship Friday.".into(),
        }]);
        assert!(preamble.contains("Launch review"));
        assert!(preamble.contains("Decided to ship Friday."));
        assert_eq!(memory_preamble(&[]), "");
    }

    /// The transcript, calendar, vocabulary, and memory all reach the
    /// prompt, and the recipe's instructions reach the writer.
    #[test]
    fn generate_passes_context_and_retries_on_context_window() {
        let entries = vec![TranscriptEntry::new(
            MeetingSource::Microphone,
            0,
            4_000,
            "We should ship on Friday.",
        )];
        let calendar = MeetingCalendar {
            title: "Launch review".into(),
            attendees: vec!["Priya".into()],
            ..Default::default()
        };
        let mut calls = 0;
        let note = generate(
            &recipe(true, false, false),
            &[RecentMeeting {
                title: "Kickoff".into(),
                summary: "Chose the date.".into(),
            }],
            &entries,
            Labels::default(),
            Some(&calendar),
            &["Hex".to_owned()],
            10_000,
            Instant::now() + Duration::from_secs(5),
            |instructions, prompt, _timeout| {
                calls += 1;
                if calls == 1 {
                    return Err(GenerationError::ContextWindow);
                }
                assert!(instructions.contains("## Action items"));
                assert!(instructions.contains("Keep it terse."));
                assert!(prompt.contains("Calendar event: Launch review"));
                assert!(prompt.contains("Vocabulary"));
                assert!(prompt.contains("Kickoff"));
                assert!(prompt.contains("ship on Friday"));
                Ok("## Action items\n- Ship on Friday".to_owned())
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(note.action_items, vec!["Ship on Friday".to_owned()]);
    }

    /// Memory reads the newest finished meetings with notes, and skips both
    /// the meeting being noted and anything unfinished.
    #[test]
    fn recent_meetings_skip_the_meeting_being_noted() {
        let root = std::env::temp_dir().join(format!(
            "hex-recipe-memory-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let manifest = |id: &str,
                        title: &str,
                        summary: &str,
                        created_at_ms: u64,
                        status: &str| {
            serde_json::json!({
                "schema_version": 1,
                "id": id,
                "title": title,
                "status": status,
                "created_at_ms": created_at_ms,
                "ended_at_ms": created_at_ms + 60_000,
                "duration_ms": 60_000,
                "system": {"file": "system.wav", "samples": 0, "dropped_packets": 0},
                "microphone": {"file": "microphone.wav", "samples": 0, "dropped_packets": 0},
                "error": null,
                "notes": {"title": title, "summary": summary}
            })
        };
        let write = |id: &str, value: serde_json::Value| {
            let directory = root.join(id);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("manifest.json"), value.to_string()).unwrap();
        };
        write(
            "exclude-me",
            manifest("exclude-me", "This one", "being noted now", 300, "complete"),
        );
        write("older", manifest("older", "Kickoff", "Chose the date.", 100, "complete"));
        write("newer", manifest("newer", "Launch review", "Ship on Friday.", 200, "complete"));
        write(
            "unfinished",
            manifest("unfinished", "Draft", "still recording", 400, "recording"),
        );
        std::fs::create_dir_all(root.join("empty")).unwrap();

        let recent = recent_meetings(&root, "exclude-me");
        assert_eq!(
            recent,
            vec![
                RecentMeeting { title: "Launch review".into(), summary: "Ship on Friday.".into() },
                RecentMeeting { title: "Kickoff".into(), summary: "Chose the date.".into() },
            ]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The deadline is a failure, not a hang.
    #[test]
    fn a_passed_deadline_fails() {
        let entries = vec![TranscriptEntry::new(
            MeetingSource::Microphone,
            0,
            4_000,
            "Hello there.",
        )];
        let error = generate(
            &recipe(true, true, true),
            &[],
            &entries,
            Labels::default(),
            None,
            &[],
            10_000,
            Instant::now() - Duration::from_secs(1),
            |_instructions, _prompt, _timeout| Ok(String::new()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("in time"));
    }
}
