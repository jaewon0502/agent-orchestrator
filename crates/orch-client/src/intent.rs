//! What a sentence asks for, read without a model (DESIGN.md §18.1): a small table of words and
//! the ids orch gives out. `orch "<sentence>"` and the input line of the screens share it.
//!
//! Every word has to be in the table. A denial, a second action or anything else the sentence
//! says leaves it unread, and it is then the person's to say whether it is a new goal. What is
//! read is only a proposal: a caller sends nothing before the person confirmed it.

use orch_contract::{
    ActionParams, Snapshot, TodoItem, TodoKind,
    ids::{Kind, parse_id},
};

/// One thing orch already does, with its target.
#[derive(Clone, Debug, PartialEq)]
pub enum Intent {
    /// A stop, a pause or a resume, as it is sent.
    Act(ActionParams),
    /// Lift the hold of this card or lineage. [`held`] finds its row.
    Release(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Verb {
    Stop,
    Pause,
    Resume,
    Release,
}

enum Word {
    Verb(Verb),
    /// The noun of a hold. It does nothing without a verb of release.
    Hold,
    /// A card, a model or a vendor, which has to be named too.
    One,
    /// Everything, so nothing may be named.
    All,
    Vendor(&'static str),
    Filler,
}

fn english(word: &str) -> Option<Word> {
    Some(match word {
        "stop" | "halt" => Word::Verb(Verb::Stop),
        "pause" => Word::Verb(Verb::Pause),
        "resume" | "continue" => Word::Verb(Verb::Resume),
        "release" | "unhold" | "lift" => Word::Verb(Verb::Release),
        "hold" => Word::Hold,
        "card" | "model" | "vendor" => Word::One,
        "all" | "everything" => Word::All,
        "please" | "now" | "the" | "of" | "on" => Word::Filler,
        _ => Word::Vendor(vendor(word)?),
    })
}

/// The vendor a person means by `name`: the company, its CLI or its models.
#[must_use]
pub fn vendor(name: &str) -> Option<&'static str> {
    Some(match name {
        "anthropic" | "claude" => "anthropic",
        "openai" | "codex" => "openai",
        "google" | "gemini" | "agy" => "google",
        _ => return None,
    })
}

/// The words of the row `name` in the Korean table, a file because engine-side sources hold no
/// Korean (R5).
fn row(name: &str) -> impl Iterator<Item = &'static str> {
    include_str!("intent_ko.txt")
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
        .unwrap_or_default()
        .split_whitespace()
}

/// The verb that `word` starts with, and its ending.
fn stem(word: &str) -> Option<(Word, &str)> {
    ["stop", "pause", "resume", "release"]
        .iter()
        .find_map(|name| {
            let ending = row(name).find_map(|stem| word.strip_prefix(stem))?;
            Some((english(name)?, ending))
        })
}

fn is_particle(word: &str) -> bool {
    row("particle").any(|p| p == word)
}

fn korean(word: &str) -> Option<Word> {
    let noun = |word: &str| {
        // An ending written apart: "정지 해 줘".
        if row("ending").any(|w| w == word) {
            return Some(Word::Filler);
        }
        let names = [
            "hold",
            "card",
            "all",
            "anthropic",
            "openai",
            "google",
            "please",
        ];
        let name = names.iter().find(|name| row(name).any(|w| w == word))?;
        english(name)
    };
    let verb = || {
        let (verb, ending) = stem(word)?;
        let mut endings = row("ending").chain(row("attached"));
        (ending.is_empty() || endings.any(|e| e == ending)).then_some(verb)
    };
    noun(word)
        .or_else(|| row("particle").find_map(|p| noun(word.strip_suffix(p)?)))
        .or_else(verb)
}

/// `sentence` with the words apart that the table has as one or as two.
fn spaced(sentence: &str) -> String {
    let split: Vec<_> = row("split").collect();
    let joined = split.chunks(2).fold(sentence.to_owned(), |s, two| {
        s.replace(&two.join(" "), &two.concat())
    });
    row("hold").fold(joined, |s, hold| s.replace(hold, &format!(" {hold} ")))
}

/// The ASCII start of a word and what follows it. "L42를": an id takes its particle without a
/// space.
fn parts(word: &str) -> (&str, &str) {
    let word = word.trim_matches(['.', ',', '!', '?', '~', '"', '“', '”']);
    word.split_at(word.find(|c: char| !c.is_ascii()).unwrap_or(word.len()))
}

/// Whether a sentence that [`read`] left unread still speaks of an action of the table, or of
/// something by its id: "멈추지 마", "G3 멈춰", "A221 승인". The person may not mean a goal.
#[must_use]
pub fn mentions(sentence: &str) -> bool {
    spaced(sentence).split_whitespace().any(|word| {
        let (ascii, rest) = parts(word);
        parse_id(&ascii.to_ascii_uppercase(), None).is_ok()
            || matches!(
                english(&ascii.to_ascii_lowercase()),
                Some(Word::Verb(_) | Word::Hold)
            )
            || row("hold").any(|hold| hold == rest)
            || stem(rest).is_some()
    })
}

/// The goal that `sentence` names by its id.
#[must_use]
pub fn goal(sentence: &str) -> Option<String> {
    sentence.split_whitespace().find_map(|word| {
        let id = parts(word).0.to_ascii_uppercase();
        parse_id(&id, Some(Kind::Goal)).is_ok().then_some(id)
    })
}

/// The one action `sentence` names, or `None` when it says anything else.
#[must_use]
pub fn read(sentence: &str) -> Option<Intent> {
    let (mut verb, mut target) = (None, None);
    let (mut hold, mut one, mut all) = (false, false, false);
    for word in spaced(sentence).split_whitespace() {
        let (ascii, rest) = parts(word);
        let found = if ascii.is_empty() {
            if is_particle(rest) || rest.is_empty() {
                Word::Filler
            } else {
                korean(rest)?
            }
        } else if !rest.is_empty() && !is_particle(rest) {
            return None;
        } else if let Some(word) = english(&ascii.to_ascii_lowercase()) {
            word
        } else {
            // One sentence names one target.
            if target.replace(named(ascii)?).is_some() {
                return None;
            }
            continue;
        };
        match found {
            Word::Verb(v) if verb.replace(v).is_some() => return None,
            Word::Vendor(v) if target.replace(("vendor", v.to_owned())).is_some() => return None,
            Word::Hold => hold = true,
            Word::One => one = true,
            Word::All => all = true,
            Word::Verb(_) | Word::Vendor(_) | Word::Filler => {}
        }
    }
    let verb = verb?;
    if (one && target.is_none()) || (all && target.is_some()) || (hold && verb != Verb::Release) {
        return None;
    }
    let (scope, target) = match (verb, target) {
        (Verb::Release, Some(("card" | "lineage", id))) => return Some(Intent::Release(id)),
        (Verb::Release, _) | (Verb::Pause, Some(_)) | (_, Some(("lineage", _))) => return None,
        (_, Some((scope, id))) => (scope, Some(id)),
        (_, None) => ("all", None),
    };
    let scope = scope.to_owned();
    Some(Intent::Act(match verb {
        Verb::Pause => ActionParams::Pause { scope, target },
        Verb::Resume => ActionParams::Resume { scope, target },
        Verb::Stop | Verb::Release => ActionParams::Stop { scope, target },
    }))
}

/// A card, a lineage or an offering by the id orch shows for it.
fn named(word: &str) -> Option<(&'static str, String)> {
    let id = word.to_ascii_uppercase();
    match parse_id(&id, None) {
        Ok((Kind::Card, _)) => return Some(("card", id)),
        Ok((Kind::Lineage, _)) => return Some(("lineage", id)),
        Ok(_) => return None,
        Err(_) => {}
    }
    // `<harness>.<route>.<alias>.<effort>`. A version has fewer parts.
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    let offering = word.split('.').count() >= 4
        && word
            .split('.')
            .all(|p| !p.is_empty() && p.chars().all(plain));
    offering.then(|| ("offering", word.to_owned()))
}

/// The row that waits for the person to lift the hold of `id`, a card or a lineage. `None` when
/// nothing is held there, or more than one card is.
#[must_use]
pub fn held<'a>(snapshot: &'a Snapshot, id: &str) -> Option<&'a TodoItem> {
    let card = |item: &TodoItem| {
        let target = item.target.as_ref()?;
        snapshot.cards.iter().find(|c| c.card_id == target.id)
    };
    let named = |item: &&TodoItem| {
        item.kind == TodoKind::Unhold
            && card(item).is_some_and(|c| c.card_id == id || c.lineage_id == id)
    };
    let mut rows = snapshot.todo.decide_now.iter().filter(named);
    let row = rows.next()?;
    rows.next().is_none().then_some(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stop(scope: &str, target: Option<&str>) -> Option<Intent> {
        Some(Intent::Act(ActionParams::Stop {
            scope: scope.into(),
            target: target.map(str::to_owned),
        }))
    }

    fn resume(scope: &str, target: Option<&str>) -> Option<Intent> {
        Some(Intent::Act(ActionParams::Resume {
            scope: scope.into(),
            target: target.map(str::to_owned),
        }))
    }

    #[test]
    fn one_action_and_its_target_are_read_in_both_languages() {
        for text in [
            "멈춰",
            "멈춰!",
            "지금 다 멈춰 줘",
            "전체 정지",
            "모두 정지해 주세요",
            "stop everything",
            "Please stop now.",
            "중단해 줘",
            "그만",
        ] {
            assert_eq!(read(text), stop("all", None), "{text}");
        }
        for text in ["C00123 멈춰", "카드 c00123을 정지해줘", "stop card C00123"] {
            assert_eq!(read(text), stop("card", Some("C00123")), "{text}");
        }
        for text in ["codex 멈춰 줘", "코덱스를 정지", "stop openai"] {
            assert_eq!(read(text), stop("vendor", Some("openai")), "{text}");
        }
        for text in ["구글 쪽만 멈춰", "agy 멈춰"] {
            assert_eq!(read(text), stop("vendor", Some("google")), "{text}");
        }
        let offering = "agy.google_plan.default.high";
        assert_eq!(
            read(&format!("{offering} 정지")),
            stop("offering", Some(offering))
        );
        let pause = Some(Intent::Act(ActionParams::Pause {
            scope: "all".into(),
            target: None,
        }));
        for text in [
            "일시정지",
            "일시 정지 해 줘",
            "일시중지",
            "일시 중지해 줘",
            "pause",
        ] {
            assert_eq!(read(text), pause, "{text}");
        }
        for text in ["재개", "계속해 줘", "resume everything"] {
            assert_eq!(read(text), resume("all", None), "{text}");
        }
        assert_eq!(read("C00123 재개해 줘"), resume("card", Some("C00123")));
        for text in [
            "L42 보류 풀어 줘",
            "L42의 보류를 풀어 주세요",
            "l42 보류해제",
            "L42 해제",
            "release L42",
            "lift the hold on L42",
        ] {
            assert_eq!(read(text), Some(Intent::Release("L42".into())), "{text}");
        }
        assert_eq!(
            read("C00123 보류 해제해 줘"),
            Some(Intent::Release("C00123".into()))
        );
    }

    /// A denial and a second action must never turn into what they deny (§18.1), and a goal
    /// that talks of stopping is a goal.
    #[test]
    fn anything_more_leaves_the_sentence_unread() {
        for text in [
            "",
            "멈추지 마",
            "정지하지 마",
            "L42 보류 해제하지 마",
            "L42 말고 L43 보류 풀어 줘",
            "보류 안 해제",
            "don't stop",
            "do not stop",
            "정지 해제",
            "멈추고 재개해 줘",
            "stop and resume",
            "C00123 C00124 멈춰",
            "codex claude 멈춰",
            // Nothing to act on, or nothing orch does.
            "보류 풀어 줘",
            "C00123 보류",
            "카드 멈춰",
            "전체 C00123 멈춰",
            "G3 멈춰",
            "L42 멈춰",
            "C00123 일시정지",
            "A221 승인",
            "v1.2.3 정지",
            // Goals.
            "페이지에 멈춰 버튼을 추가해 줘",
            "Add a stop button",
            "로그인 화면 만들어 줘",
            "stop the flicker in index.html",
        ] {
            assert_eq!(read(text), None, "{text}");
        }
    }

    /// What the input line asks about before it starts a goal (§18.1).
    #[test]
    fn an_unread_sentence_with_an_action_or_an_id_is_told_from_a_goal() {
        for text in [
            "멈추지 마",
            "정지하지 마!",
            "보류 풀어 줘",
            "카드 멈춰",
            "G3 멈춰",
            "멈추고 재개해 줘",
            "C00012 이제 그만해",
            "L19 승인",
            "a221을 승인해 줘",
            "don't stop",
        ] {
            assert_eq!(read(text), None, "{text}");
            assert!(mentions(text), "{text}");
        }
        for text in [
            "로그인 화면 만들어 줘",
            "모든 카드의 색을 바꿔 줘",
            "claude 로고를 넣어 줘",
            "Add a page for v1.2.3",
        ] {
            assert!(!mentions(text), "{text}");
        }
    }

    #[test]
    fn a_hold_is_found_by_its_card_or_its_lineage() {
        let doc: serde_json::Value =
            serde_json::from_str(include_str!("../../orch-mock/scenarios/home_running.json"))
                .unwrap();
        let mut snapshot: Snapshot = serde_json::from_value(doc["snapshot"].clone()).unwrap();
        let mut rows = snapshot.todo.decide_now.iter();
        let row = rows.find(|i| i.item_id == "unhold:C00014").unwrap().clone();
        for id in ["C00014", "L14"] {
            assert_eq!(held(&snapshot, id), Some(&row));
        }
        assert_eq!(held(&snapshot, "C99999"), None);
        // Two held cards of one lineage: neither is meant more than the other.
        snapshot.todo.decide_now.push(row);
        assert_eq!(held(&snapshot, "L14"), None);
    }
}
