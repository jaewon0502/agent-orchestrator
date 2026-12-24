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
        "anthropic" | "claude" => Word::Vendor("anthropic"),
        "openai" | "codex" => Word::Vendor("openai"),
        "google" | "gemini" => Word::Vendor("google"),
        _ => return None,
    })
}

const PARTICLES: [&str; 8] = ["을", "를", "은", "는", "이", "가", "만", "의"];

/// What a Korean verb of the table may end in. An ending that denies is not one of them.
const ENDINGS: [&str; 14] = [
    "",
    "해",
    "해줘",
    "해줘요",
    "해주세요",
    "해라",
    "하자",
    "하기",
    "줘",
    "줘요",
    "주세요",
    "라",
    "자",
    "기",
];

fn korean(word: &str) -> Option<Word> {
    let noun = |word: &str| {
        Some(match word {
            "보류" => Word::Hold,
            "카드" | "모델" | "회사" => Word::One,
            "전체" | "전부" | "모두" | "다" => Word::All,
            "클로드" => Word::Vendor("anthropic"),
            "코덱스" => Word::Vendor("openai"),
            "제미나이" | "구글" => Word::Vendor("google"),
            "쪽" | "지금" | "바로" | "당장" | "좀" => Word::Filler,
            // An ending written apart: "정지 해 줘".
            _ if !word.is_empty() && ENDINGS[..11].contains(&word) => Word::Filler,
            _ => return None,
        })
    };
    let verb = |(stem, verb): &(&str, Verb)| {
        let ending = word.strip_prefix(stem)?;
        ENDINGS.contains(&ending).then_some(Word::Verb(*verb))
    };
    let stems = [
        ("일시정지", Verb::Pause),
        ("멈춰", Verb::Stop),
        ("멈추", Verb::Stop),
        ("멈춤", Verb::Stop),
        ("정지", Verb::Stop),
        ("중지", Verb::Stop),
        ("재개", Verb::Resume),
        ("계속", Verb::Resume),
        ("풀어", Verb::Release),
        ("해제", Verb::Release),
    ];
    noun(word)
        .or_else(|| PARTICLES.iter().find_map(|p| noun(word.strip_suffix(p)?)))
        .or_else(|| stems.iter().find_map(verb))
}

/// The one action `sentence` names, or `None` when it says anything else.
#[must_use]
pub fn read(sentence: &str) -> Option<Intent> {
    let sentence = sentence
        .replace("일시 정지", "일시정지")
        .replace("보류", " 보류 ");
    let (mut verb, mut target) = (None, None);
    let (mut hold, mut one, mut all) = (false, false, false);
    for word in sentence.split_whitespace() {
        let word = word.trim_matches(['.', ',', '!', '?', '~', '"', '“', '”']);
        // "L42를": an id takes its particle without a space.
        let end = word.find(|c: char| !c.is_ascii()).unwrap_or(word.len());
        let (ascii, rest) = word.split_at(end);
        let found = if ascii.is_empty() {
            if PARTICLES.contains(&rest) || rest.is_empty() {
                Word::Filler
            } else {
                korean(rest)?
            }
        } else if !rest.is_empty() && !PARTICLES.contains(&rest) {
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
    let parts = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    let offering = word.split('.').count() >= 4
        && word
            .split('.')
            .all(|p| !p.is_empty() && p.chars().all(parts));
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
        ] {
            assert_eq!(read(text), stop("all", None), "{text}");
        }
        for text in ["C00123 멈춰", "카드 c00123을 정지해줘", "stop card C00123"] {
            assert_eq!(read(text), stop("card", Some("C00123")), "{text}");
        }
        for text in ["codex 멈춰 줘", "코덱스를 정지", "stop openai"] {
            assert_eq!(read(text), stop("vendor", Some("openai")), "{text}");
        }
        assert_eq!(read("구글 쪽만 멈춰"), stop("vendor", Some("google")));
        let offering = "agy.google_plan.default.high";
        assert_eq!(
            read(&format!("{offering} 정지")),
            stop("offering", Some(offering))
        );
        let pause = Some(Intent::Act(ActionParams::Pause {
            scope: "all".into(),
            target: None,
        }));
        for text in ["일시정지", "일시 정지 해 줘", "pause"] {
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
