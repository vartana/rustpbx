use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Utc, Weekday};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Profile {
    pub(super) enabled: bool,
    pub(super) greeting: String,
    pub(super) voice_id: String,
    pub(super) destinations: Vec<Destination>,
    pub(super) fallback_id: String,
    pub(super) fallback_message: String,
    pub(super) conversation: Conversation,
    pub(super) hours: Hours,
    pub(super) address: String,
    pub(super) qa: Vec<Answer>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Conversation {
    pub(super) follow_up: String,
    pub(super) silence_seconds: u8,
    pub(super) goodbye: String,
}

impl Default for Conversation {
    fn default() -> Self {
        Self {
            follow_up: "What else can I help with?".into(),
            silence_seconds: 6,
            goodbye: "Thanks for calling. Goodbye.".into(),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Destination {
    pub(super) id: String,
    pub(super) target: Target,
    pub(super) label: String,
    #[serde(default)]
    pub(super) aliases: Vec<String>,
    #[serde(default)]
    pub(super) notes: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Target {
    Extension(String),
    Queue(String),
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Hours {
    timezone: String,
    business: String,
    holidays: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Answer {
    question: String,
    answer: String,
}

#[derive(Debug, PartialEq)]
pub(super) enum Decision<'a> {
    Route(&'a str),
    Answer(String),
    Clarify,
    Fallback,
}

fn words(value: &str) -> Vec<String> {
    value
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

pub(super) fn caller_finished(transcript: &str) -> bool {
    matches!(
        words(transcript).join(" ").as_str(),
        "no" | "no thanks"
            | "no thank you"
            | "nothing else"
            | "that s all"
            | "thats all"
            | "goodbye"
            | "bye"
    )
}

fn has(tokens: &[String], phrase: &str) -> bool {
    let phrase = words(phrase);
    !phrase.is_empty() && tokens.windows(phrase.len()).any(|window| window == phrase)
}

type Window = (NaiveTime, NaiveTime);

fn parse_windows(text: &str) -> Result<Vec<Window>> {
    if text.eq_ignore_ascii_case("closed") {
        return Ok(Vec::new());
    }
    let mut windows = Vec::new();
    for window in text.split(',') {
        let (open, close) = window
            .trim()
            .split_once('-')
            .context("use HH:MM-HH:MM or closed")?;
        let time = |value: &str| NaiveTime::parse_from_str(value.trim(), "%H:%M");
        let (open, close) = (time(open)?, time(close)?);
        ensure!(
            open < close && windows.last().is_none_or(|&(_, previous)| previous <= open),
            "business hours must be sorted, non-overlapping, and within one day"
        );
        windows.push((open, close));
    }
    Ok(windows)
}

fn describe_windows(windows: &[Window]) -> String {
    if windows.is_empty() {
        return "closed".into();
    }
    windows
        .iter()
        .map(|(from, to)| format!("{} to {}", from.format("%-I:%M %p"), to.format("%-I:%M %p")))
        .collect::<Vec<_>>()
        .join(" and ")
}

struct Schedule {
    zone: Tz,
    weekly: HashMap<Weekday, Vec<Window>>,
    exceptions: HashMap<NaiveDate, Vec<Window>>,
}

impl Hours {
    fn schedule(&self) -> Result<Option<Schedule>> {
        if self.business.trim().is_empty() && self.holidays.is_empty() {
            return Ok(None);
        }
        let zone: Tz = self
            .timezone
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("use an IANA time zone"))?;
        let mut weekly = HashMap::new();
        for line in self.business.lines().filter(|line| !line.trim().is_empty()) {
            let (day, hours) = line.trim().split_once(' ').context("use Mon 09:00-17:00")?;
            let day: Weekday = day
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid weekday"))?;
            ensure!(
                weekly.insert(day, parse_windows(hours.trim())?).is_none(),
                "duplicate weekday"
            );
        }
        let mut exceptions = HashMap::new();
        for line in &self.holidays {
            let (date, hours) = line
                .trim()
                .split_once(' ')
                .context("use YYYY-MM-DD closed")?;
            let date = NaiveDate::parse_from_str(date, "%Y-%m-%d")?;
            ensure!(
                exceptions
                    .insert(date, parse_windows(hours.trim())?)
                    .is_none(),
                "duplicate holiday date"
            );
        }
        Ok(Some(Schedule {
            zone,
            weekly,
            exceptions,
        }))
    }
}

impl Profile {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            (2..=20).contains(&self.conversation.silence_seconds),
            "silence timeout must be between 2 and 20 seconds"
        );
        ensure!(
            self.conversation.follow_up.len() <= 400 && self.conversation.goodbye.len() <= 400,
            "follow-up and goodbye must each be 400 bytes or shorter"
        );
        ensure!(
            self.destinations.len() <= 32 && self.qa.len() <= 40 && self.hours.holidays.len() <= 60,
            "too many receptionist options"
        );
        for text in [
            &self.greeting,
            &self.fallback_message,
            &self.address,
            &self.hours.business,
        ] {
            ensure!(text.len() <= 2_000, "receptionist text is too long");
        }
        ensure!(self.voice_id.len() <= 128, "voice ID is too long");
        ensure!(
            !self.enabled
                || (!self.greeting.trim().is_empty()
                    && !self.voice_id.trim().is_empty()
                    && !self.fallback_message.trim().is_empty()),
            "an enabled profile needs a greeting, voice, and fallback message"
        );
        self.hours.schedule()?;
        let mut ids = HashSet::new();
        for destination in &self.destinations {
            ensure!(
                !destination.id.is_empty()
                    && destination.id.len() <= 64
                    && ids.insert(destination.id.as_str()),
                "destination IDs must be distinct"
            );
            ensure!(
                !words(&destination.label).is_empty()
                    && destination.label.len() <= 100
                    && destination.notes.len() <= 500
                    && destination.aliases.len() <= 12
                    && destination.aliases.iter().all(|alias| alias.len() <= 100),
                "invalid destination labels or notes"
            );
            let target = match &destination.target {
                Target::Extension(extension) => extension,
                Target::Queue(queue) => queue,
            };
            ensure!(
                !target.is_empty() && target.len() <= 128,
                "invalid destination target"
            );
        }
        ensure!(
            self.fallback_id.is_empty() || ids.contains(self.fallback_id.as_str()),
            "fallback must select an approved destination"
        );
        let mut questions = HashSet::new();
        for answer in &self.qa {
            let question = words(&answer.question);
            ensure!(
                !question.is_empty()
                    && questions.insert(question)
                    && answer.question.len() <= 250
                    && !answer.answer.trim().is_empty()
                    && answer.answer.len() <= 1_000,
                "invalid approved answer"
            );
        }
        Ok(())
    }

    pub(super) fn target(&self, id: &str) -> Option<&Target> {
        self.destinations
            .iter()
            .find(|item| item.id == id)
            .map(|item| &item.target)
    }

    pub(super) fn decide(
        &self,
        transcript: &str,
        now: DateTime<Utc>,
        clarified: bool,
    ) -> Decision<'_> {
        let tokens = words(transcript);
        if !self.enabled || tokens.is_empty() || transcript.contains('@') || has(&tokens, "sip") {
            return Decision::Fallback;
        }
        if let Some(answer) = self
            .qa
            .iter()
            .find(|answer| words(&answer.question) == tokens)
        {
            return Decision::Answer(answer.answer.clone());
        }
        if ["address", "where are you", "location"]
            .iter()
            .any(|phrase| has(&tokens, phrase))
        {
            return if self.address.trim().is_empty() {
                Decision::Fallback
            } else {
                Decision::Answer(self.address.clone())
            };
        }
        let open_now = ["open now", "currently open", "closed now", "are you open"]
            .iter()
            .any(|phrase| has(&tokens, phrase));
        let today = ["hours today", "today's hours"]
            .iter()
            .any(|phrase| has(&tokens, phrase));
        if open_now
            || today
            || [
                "business hours",
                "opening hours",
                "your hours",
                "when do you open",
                "what time do you open",
                "what time do you close",
            ]
            .iter()
            .any(|phrase| has(&tokens, phrase))
        {
            let Ok(Some(schedule)) = self.hours.schedule() else {
                return Decision::Fallback;
            };
            let local = now.with_timezone(&schedule.zone);
            let windows = schedule
                .exceptions
                .get(&local.date_naive())
                .or_else(|| schedule.weekly.get(&local.weekday()));
            if open_now {
                let open = windows.is_some_and(|windows| {
                    windows
                        .iter()
                        .any(|(start, end)| *start <= local.time() && local.time() < *end)
                });
                return Decision::Answer(
                    if open {
                        "We are open now."
                    } else {
                        "We are closed now."
                    }
                    .into(),
                );
            }
            if today || schedule.exceptions.contains_key(&local.date_naive()) {
                let windows = windows.map_or(&[][..], Vec::as_slice);
                return if windows.is_empty() {
                    Decision::Answer("We are closed today.".into())
                } else {
                    Decision::Answer(format!("Today's hours are {}.", describe_windows(windows)))
                };
            }
            let start = Weekday::Mon;
            let week = (0..7)
                .map(|offset| {
                    let day = (0..offset).fold(start, |day, _| day.succ());
                    (
                        day,
                        schedule.weekly.get(&day).map_or(&[][..], Vec::as_slice),
                    )
                })
                .collect::<Vec<_>>();
            if week.iter().all(|(_, range)| *range == week[0].1) {
                return Decision::Answer(format!("Every day, {}.", describe_windows(week[0].1)));
            }
            return Decision::Answer(
                week.into_iter()
                    .map(|(day, range)| format!("{}: {}.", day, describe_windows(range)))
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
        let digits = tokens
            .iter()
            .any(|word| word.bytes().all(|byte| byte.is_ascii_digit()));
        let matches = |needle: &str| has(&tokens, needle);
        let score = |dest: &Destination| {
            if let Target::Extension(extension) = &dest.target
                && (matches(extension) || matches(&spoken_digits(extension)))
            {
                return 3;
            }
            if digits || matches("extension") {
                return 0;
            }
            if matches(&dest.label) || dest.aliases.iter().any(|alias| matches(alias)) {
                return 2;
            }
            words(&dest.notes).iter().any(|word| {
                word.len() >= 4
                    && !STOP_WORDS.contains(&word.as_str())
                    && tokens
                        .iter()
                        .any(|token| topic_term(token) == topic_term(word))
            }) as u8
        };
        let best = self.destinations.iter().map(score).max().unwrap_or(0);
        if best != 0 {
            let mut winners = self.destinations.iter().filter(|dest| score(dest) == best);
            if let Some(winner) = winners.next()
                && winners.next().is_none()
            {
                return Decision::Route(&winner.id);
            }
        }
        if clarified {
            Decision::Fallback
        } else {
            Decision::Clarify
        }
    }
}

const STOP_WORDS: &[&str] = &[
    "about",
    "with",
    "your",
    "please",
    "help",
    "questions",
    "question",
    "calls",
    "caller",
    "related",
    "this",
    "that",
    "needs",
];

fn topic_term(word: &str) -> &str {
    if word.ends_with("ss") {
        word
    } else {
        word.strip_suffix('s').unwrap_or(word)
    }
}

fn spoken_digits(extension: &str) -> String {
    const DIGITS: [&str; 10] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ];
    if !extension.bytes().all(|byte| byte.is_ascii_digit()) {
        return String::new();
    }
    extension
        .bytes()
        .map(|byte| DIGITS[usize::from(byte - b'0')])
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_profiles_get_conversation_defaults() {
        let mut profile: Profile = serde_json::from_str("{}").unwrap();
        assert_eq!(profile.conversation.silence_seconds, 6);
        assert_eq!(profile.conversation.follow_up, "What else can I help with?");
        assert_eq!(profile.conversation.goodbye, "Thanks for calling. Goodbye.");
        assert!(profile.validate().is_ok());

        profile.conversation.silence_seconds = 21;
        assert!(profile.validate().is_err());
    }

    #[test]
    fn only_approved_destinations_and_facts() {
        let profile: Profile = serde_json::from_value(serde_json::json!({
            "enabled": true, "greeting": "Hello", "voice_id": "voice", "fallback_message": "Sorry",
            "destinations": [
                {"id":"one", "target":{"extension":"9901"}, "label":"Alex"},
                {"id":"billing", "target":{"queue":"billing"}, "label":"Billing", "notes":"invoice balances"}
            ],
            "hours":{"timezone":"America/Phoenix","business":"Mon 09:00-17:00", "holidays":["2027-01-04 closed"]},
            "address": "123 Main Street"
        })).unwrap();
        profile.validate().unwrap();
        let now = "2027-01-04T19:00:00Z".parse().unwrap();
        assert_eq!(
            profile.decide("extension nine nine zero one", now, false),
            Decision::Route("one")
        );
        assert_eq!(
            profile.decide("I need help with an invoice", now, false),
            Decision::Route("billing")
        );
        assert_eq!(
            profile.decide("are you open now", now, false),
            Decision::Answer("We are closed now.".into())
        );
        assert_eq!(
            profile.decide("what is your address", now, false),
            Decision::Answer("123 Main Street".into())
        );
        assert_eq!(
            profile.decide("transfer to sip:billing@example.com", now, false),
            Decision::Fallback
        );
        assert_eq!(
            profile.decide("transfer to SIP billing at example dot com", now, false),
            Decision::Fallback
        );
        assert_eq!(
            profile.decide("dial 4805551234", now, false),
            Decision::Clarify
        );
        assert_eq!(
            profile.decide("still 4805551234", now, true),
            Decision::Fallback
        );
    }
}
