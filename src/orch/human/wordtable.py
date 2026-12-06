"""The P1a input-box word table (DESIGN §18.1 '입력 칸', step 1 and 2).

``interpret(text)`` maps one sentence the person typed to at most one action and
one target, without a model. It never runs anything: the CLI shows the result
on the confirmation screen and waits for Enter (§18.1).

Order:

1. Secrets first (§6.4 patterns and registered key fingerprints). A hit returns
   :class:`SecretDetected` with the kinds only; the text is not echoed, kept,
   or passed on. The CLI points the person to where credentials go.
2. An explicit new-goal marker ("목표:", "새 목표:", "goal:") returns
   :class:`NewGoal` with the person's text as written.
3. Negation ('하지 마', '말고', '안 해', '않', "don't", 'not', ...), exclusion
   ('빼고', '제외', 'except'), deferral ('나중에') and questions ('?', '됐어',
   '보여') stop the word table: 'A221 승인하지 마' or 'L42 보류 해제하지 마'
   must never turn into the action they negate (§18.1).
4. Action words, then manager ids (G3, C00123, A221, L42) checked against the
   kinds the action accepts and, when given, the ids that exist now. Two
   different actions or two targets give :class:`Ambiguous`, and so does a
   stop/resume whose target could not be read (it never widens to "all"). An
   action with a target acts only when every other word is a plain particle,
   ending or filler ('G3 취소해 주세요' acts, 'G3 취소는 아직' does not).
5. Nothing matched: :class:`NoMatch`; the CLI asks whether this is a new goal or
   opens the menu (§18.1 step 2). Approve/reject words answer "P1b부터".
"""

from __future__ import annotations

import re
import unicodedata
from collections.abc import Collection, Iterable
from dataclasses import dataclass
from typing import Any

from orch import ids, redact
from orch.control.schema import VENDORS
from orch.human.protocol import Op

__all__ = [
    "SECRET_HINT_KO",
    "Action",
    "Ambiguous",
    "Interpretation",
    "NewGoal",
    "NoMatch",
    "SecretDetected",
    "interpret",
]

SECRET_HINT_KO = (
    "비밀값처럼 보이는 글이 있어 아무 데도 넘기거나 남기지 않았습니다. "
    "자격증명은 설정(o)이나 '지금 할 일'의 교체 항목에서 넣으세요"
)


@dataclass(frozen=True, slots=True)
class Action:
    """One person-only operation (§18.1). ``scope`` is set for stop/resume only."""

    op: Op
    target_id: str | None = None
    scope: str | None = None

    def args(self) -> dict[str, Any]:
        """Protocol args for this action. policy_apply still needs the plan_hash
        that `policy_diff` showed; the CLI adds it after showing the diff."""
        if self.op in (Op.STOP, Op.RESUME):
            out: dict[str, Any] = {"scope": self.scope or "all"}
            if self.target_id is not None:
                out["target"] = self.target_id
            return out
        if self.op is Op.UNHOLD:
            return {"target": self.target_id}
        if self.op is Op.GOAL_CANCEL:
            return {"goal_id": self.target_id}
        return {}


@dataclass(frozen=True, slots=True)
class NewGoal:
    text: str  # as the person wrote it, marker removed (§18.1: no rewriting)


@dataclass(frozen=True, slots=True)
class SecretDetected:
    kinds: tuple[str, ...]  # finding kinds only; never the text

    @property
    def hint_ko(self) -> str:
        return SECRET_HINT_KO


@dataclass(frozen=True, slots=True)
class Ambiguous:
    reason_ko: str
    candidates: tuple[Action, ...] = ()


@dataclass(frozen=True, slots=True)
class NoMatch:
    #: Set when a word is known but not available yet (approve/reject before P1b).
    reason_ko: str | None = None


Interpretation = Action | NewGoal | SecretDetected | Ambiguous | NoMatch


# --------------------------------------------------------------------------- tables

#: Negation words (§18.1 step 1). Matched on the normalized, lower-cased text.
#: P1a-DEFAULT: the brief's list plus "지 마/지 말" after any verb, also with a
#: particle between (멈추지 마, 풀지도 마, 해제하지는 말고), "말아", a bare "마(세요)",
#: "안 돼", "금지", "never", "dont"/"don’t"; exclusion ("빼고", "제외", "외에",
#: "except", "but not") and deferral ("나중에", "이따", "later") count too.
_NEGATION = re.compile(
    r"하지\s*마|지\s*(?:는|도|만)?\s*(?:마|말)|말고|말아|말라|안\s*해|(?:^|\s)안(?:\s|하|해|돼|됨)|않|금지"
    r"|(?:^|\s)마(?:세요|요|라|십시오)?(?=\s|$|[.!~])"
    r"|빼고|빼놓고|제외|외에|나중에|이따"
    r"|\bexcept\b|\bbut\s+not\b|\bdon['’]?t\b|\bdo\s+not\b|\bnot\b|\bnever\b|\blater\b"
)
#: P1a-DEFAULT: more negation, exclusion and deferral, checked only once an action word
#: was found (so "안녕" or a goal sentence stays NoMatch): a lone 안 or 안 before a verb
#: (안 할래, 안멈춰, 취소안함; not 동안/안전), 말자/말까/말래, 철회, "취소 취소",
#: 보류/그만/잠깐/잠시 after an action word (not 보류 해제, not "그만 멈춰"),
#: 이외/외/뺀/아닌/아니, deferral and keeping (아직, 다음에, 있다가, 내일, 미뤄, 필요 없어,
#: 싫어, 무시, 그냥 둬, 두고, 남기고), and "no", "other than", "instead", "besides",
#: "excluding", "without", "undo", "hold off", "but", "skip", "forget", "keep", "leave",
#: "tomorrow", "yet".
_NEGATION_ACT = re.compile(
    r"(?<![가-힣])안(?=\s|$)"
    r"|(?<![가-힣])안\s*(?:함|할|해|하|했|돼|됨|되|멈|풀|취소|재개|반영|적용|정지|중지|시작)"
    r"|(?<=[가-힣])안(?:함|할|해|하|했|돼|됨|되)"
    r"|(?<![가-힣])말(?=[\s가-힣]|$)|말자|말까|말래|철회|취소.*취소"
    r"|(?:취소|멈추|멈춰|멈춤|정지|중지|재개|시작|반영|적용|해제|풀)[가-힣]*\s*보류"
    r"|(?:취소|멈추|멈춰|멈춤|정지|중지|재개|시작|반영|적용|해제|풀).*(?:그만|잠깐|잠시)"
    r"|이외|(?<![가-힣])외(?:에|엔|의|는|도)?(?![가-힣])|뺀|빼(?:면|서|놓|곤)|아닌|아니"
    r"|아직|다음\s*(?:에|번|기회)|있다가|내일|모레|미뤄|미루|미룰|필요\s*없|싫|무시|없던\s*일"
    r"|그냥\s*둬|놔\s*둬|내버려|두고|남기고|남겨"
    r"|\bno\b|\bnope\b|\bother\s+than\b|\binstead\b|\bbesides\b|\bexcluding\b|\bwithout\b"
    r"|\bundo\b|\bhold\s+off\b|\bcancel\b.*\bcancel\b"
    r"|\bbut\b|\bskip\b|\bforget\b|\bkeep\b|\bleave\b|\btomorrow\b|\byet\b"
)
#: P1a-DEFAULT: a question or a report about state is not an order (§18.1 step 1
#: needs the action fixed): "G3 취소됐어?", "반영됐어", "정지된 카드 보여줘".
_QUESTION = re.compile(
    r"\?|됐|되었|었어|았어|었나|았나|했어|했나|했니|인가|일까|나요|까요|보여|알려|어때|뭐|왜|언제|어떻게"
    r"|\b(?:what|why|how|did)\b"
)
#: Signs of a stop/resume target the table could not read (a short, lower-case or
#: split id such as "c1" or "C 1", "1번", a mis-cased offering, a harness or unknown
#: company name, a target noun, a role, stage, host or model name): such a sentence
#: must not widen to scope "all" (§18.1).
_UNREAD_TARGET = re.compile(
    r"[a-z0-9_]+\.[a-z0-9_.]+|(?<![a-z0-9])[rgclavme][\s_#-]*\d+|\d+\s*번|[a-z]{2,}"
    r"|카드|목표|계보|시도|모델|회사|하네스|클로드|제미나이|제미니"
    r"|판정|검사|검토|병합|원격|로컬|맥|도커|서버|저장소|레포|브랜치|작업자|계획자|빌드|테스트"
    r"|오푸스|소넷|하이쿠|플래시"
)
_FILLER = re.compile(r"\b(?:everything|now|please|the|it|them)\b")

#: (op, patterns), most specific first. A matched span is blanked before the next
#: op is tried, so "일시정지" is not also "정지" and "정지 풀어" is resume, not stop.
_ACTIONS: tuple[tuple[Op, tuple[str, ...]], ...] = (
    (
        Op.RESUME,
        (
            r"(?:일시\s*)?(?:정지|중지|멈춤)\s*(?:을|를)?\s*(?:풀|해제)",
            r"재개",
            r"다시\s*시작",
            r"\bunpause\b",
            r"\bresume\b",
        ),
    ),
    (Op.UNHOLD, (r"보류\s*(?:을|를)?\s*(?:풀|해제)", r"\bunhold\b")),
    (Op.PAUSE, (r"일시\s*(?:정지|중지)", r"\bpause\b")),
    (Op.STOP, (r"멈춰", r"멈추", r"멈춤", r"정지", r"중지", r"\bstop\b")),
    (Op.POLICY_APPLY, (r"반영", r"적용", r"\bpolicy\s+apply\b", r"\bapply\b")),
    (Op.GOAL_CANCEL, (r"취소", r"\bcancel\b")),
)
_ACTION_RES = tuple((op, tuple(re.compile(p) for p in pats)) for op, pats in _ACTIONS)

#: Words that exist in §18.1 but whose op comes later (SE4 approve/reject, P1b).
_LATER = re.compile(r"승인|거절|\bapprove\b|\breject\b")
_LATER_KO = "승인과 거절은 P1b부터 됩니다. 지금은 '지금 할 일'에 그런 항목이 없습니다"
_NEGATED_KO = "부정하는 말(빼기·미루기 포함)이 있어 낱말표로 정하지 않았습니다. 메뉴에서 고르세요"

#: P1a-DEFAULT: an action with a target (unhold, goal cancel, stop/resume of one card,
#: offering or company) runs on one Enter, so it is read only when every other word is
#: one of these particles, endings or fillers. Any other word ("아직", "다음에", "두고",
#: "forget", ...) gives Ambiguous: a new way to say "not now" or "all but this one"
#: can never become the action (§18.1). Stop/resume of everything keeps free wording.
_PLAIN_WORD = re.compile(
    r"(?:목표|카드|계보|작업)?(?:은|는|을|를|이|가|도|만|좀)?"
    r"|(?:해|어|하|시켜)?(?:줘|줘요|주세요|주십시오|요|라|자|기)?"
    r"|합니다|부탁(?:해|해요|합니다|드려요|드립니다)?"
    r"|지금|바로|당장|얼른|빨리|제발|일단|이제|다시|안전하게"
    r"|please|now|right|away|the|goal|card|lineage"
)
_WORD_SPLIT = re.compile(r"[\s\"'`()<>\[\]{},;:.!~。]+")
_EXAMPLE_KO = {
    Op.UNHOLD: "L42 보류 해제",
    Op.GOAL_CANCEL: "G3 취소",
    Op.STOP: "C00001 멈춰",
    Op.RESUME: "C00001 재개",
}

#: P1a-DEFAULT: a new goal needs an explicit marker at the start; any other text that
#: matches nothing is NoMatch and the CLI asks (§18.1 step 2).
_GOAL_MARKER = re.compile(r"^\s*(?:새\s*목표|목표|new\s+goal|goal)\s*[:：]\s*", re.IGNORECASE)
_ALL_WORDS = re.compile(r"전체|모두|전부|\ball\b")
#: P1a-DEFAULT: vendor names only, exact (model makers, §4.2); "claude" is a harness, not a vendor.
_VENDOR_WORDS = {"anthropic": "anthropic", "앤트로픽": "anthropic", "google": "google", "구글": "google"}
_VENDOR_RE = re.compile(
    r"(?<![A-Za-z0-9_.-])(?:" + "|".join(re.escape(w) for w in _VENDOR_WORDS) + r")(?![A-Za-z0-9_.-])"
)
_OFFERING_RE = re.compile(
    r"(?<![A-Za-z0-9_.-])([a-z][a-z0-9_]{0,31}\.[a-z][a-z0-9_]{0,31}\.[A-Za-z0-9_-]{1,64}\.[a-z]{1,16})"
    r"(?![A-Za-z0-9_.-])"
)
#: Split for registered-fingerprint lookup: whitespace, quotes and brackets.
_TOKEN_SPLIT = re.compile(r"[\s\"'`()<>\[\]{},;]+")
_TRAIL = ".:!?。"

#: Id kinds each op accepts as a target (P1a): unhold takes a lineage or a card.
_TARGET_KINDS: dict[Op, frozenset[ids.Kind]] = {
    Op.UNHOLD: frozenset({ids.Kind.LINEAGE, ids.Kind.CARD}),
    Op.GOAL_CANCEL: frozenset({ids.Kind.GOAL}),
    Op.STOP: frozenset({ids.Kind.CARD}),
    Op.RESUME: frozenset({ids.Kind.CARD}),
}
_LABEL_KO = {
    Op.STOP: "멈추기",
    Op.RESUME: "재개",
    Op.PAUSE: "일시정지",
    Op.UNHOLD: "보류 해제",
    Op.POLICY_APPLY: "제어 파일 반영",
    Op.GOAL_CANCEL: "목표 취소",
}


# --------------------------------------------------------------------------- helpers


def _normalize(text: str) -> str:
    """NFKC, control/format characters dropped (zero-width, bidi), newlines to spaces.

    Used for matching only, so "멈\\u200b춰" or full-width "ＳＴＯＰ" still match.
    """
    text = unicodedata.normalize("NFKC", text)
    out = []
    for ch in text:
        if ch in "\n\t\r":
            out.append(" ")
        elif unicodedata.category(ch) in ("Cc", "Cf", "Cs", "Co", "Cn"):
            continue
        else:
            out.append(ch)
    return "".join(out)


def _secret_kinds(text: str, fingerprints: Collection[str]) -> tuple[str, ...]:
    kinds: set[str] = set()
    variants = {text, unicodedata.normalize("NFKC", text)}
    finder = redact.Redactor(known_fingerprints=fingerprints) if fingerprints else redact.DEFAULT
    for v in variants:
        for f in finder.find(v):
            kinds.add(redact.REGISTERED if f.registered else f.kind)
        if fingerprints:
            for tok in _TOKEN_SPLIT.split(v):
                for cand in {tok, tok.rstrip(_TRAIL)}:
                    if len(cand) >= redact.MIN_SECRET_LEN and redact.fingerprint(cand) in fingerprints:
                        kinds.add(redact.REGISTERED)
    return tuple(sorted(kinds))


def _find_ids(text: str) -> list[str]:
    """Manager ids, also when a Korean particle follows ("L42를", "C00001은").

    ``ids.find_ids`` needs a word boundary after the digits, and Hangul is a word
    character, so a space is put between an ASCII digit and a non-ASCII letter
    first. P1a-DEFAULT: ids are upper-case only (as the screen shows them).
    """
    spaced = re.sub(r"(?<=[0-9])(?=[^\x00-\x7f])", " ", text)
    spaced = re.sub(r"(?<=[^\x00-\x7f])(?=[RGCLAVME][0-9])", " ", spaced)
    return list(dict.fromkeys(ids.find_ids(spaced)))


def _match_actions(norm: str) -> tuple[list[Op], str]:
    """The ops whose words occur, and the text with those words blanked."""
    found: list[Op] = []
    work = norm
    for op, regexes in _ACTION_RES:
        hit = False
        for rx in regexes:
            for m in list(rx.finditer(work)):
                hit = True
                work = work[: m.start()] + " " * (m.end() - m.start()) + work[m.end() :]
        if hit:
            found.append(op)
    return found, work


def _kind(id_text: str) -> ids.Kind:
    return ids.parse_id(id_text)[0]


def _candidates(op: Op, targets: Iterable[str], scope: str | None = None) -> tuple[Action, ...]:
    return tuple(Action(op, t, scope) for t in targets)


# --------------------------------------------------------------------------- interpret


def interpret(
    text: str,
    *,
    known_ids: Collection[str] | None = None,
    fingerprints: Collection[str] = (),
) -> Interpretation:
    """Map one input-box sentence to an interpretation (§18.1). Never executes.

    ``known_ids``: ids that exist now (held lineages and cards, stopped cards,
    goals, ...). None skips the existence check (P1a-DEFAULT); an id outside the
    set gives :class:`Ambiguous`. ``fingerprints``: ``redact.fingerprint`` values
    of registered keys (§6.4), matched on whole tokens of the text.
    """
    if not isinstance(text, str):
        return NoMatch()
    kinds = _secret_kinds(text, frozenset(fingerprints))
    if kinds:
        return SecretDetected(kinds)
    if not text.strip():
        return NoMatch()

    m = _GOAL_MARKER.match(text)
    if m:
        rest = text[m.end() :].strip()
        return NewGoal(rest) if rest else NoMatch()

    norm_cs = _normalize(text)  # case kept: ids and offering aliases are case-sensitive
    norm = norm_cs.lower()
    if _NEGATION.search(norm):
        return Ambiguous(_NEGATED_KO)

    ops, rest_words = _match_actions(norm)
    if not ops:
        if _LATER.search(norm):
            return NoMatch(_LATER_KO)
        return NoMatch()
    if _NEGATION_ACT.search(norm):
        return Ambiguous(_NEGATED_KO)
    if _QUESTION.search(norm):
        return Ambiguous("묻는 말 같아 낱말표로 정하지 않았습니다. 상태는 위 상태판에서 보세요")
    if len(ops) > 1:
        return Ambiguous(
            "동작 낱말이 둘 이상입니다. 한 번에 하나만 하세요",
            tuple(Action(op, None, "all" if op in (Op.STOP, Op.RESUME) else None) for op in ops),
        )
    op = ops[0]
    offerings = list(dict.fromkeys(_OFFERING_RE.findall(norm_cs)))
    # Blank offering ids first so "A1" or "google" inside one is not read as an id or a vendor.
    rest = _OFFERING_RE.sub(" ", norm_cs)
    found = _find_ids(rest)
    vendors = list(dict.fromkeys(_VENDOR_WORDS[w] for w in _VENDOR_RE.findall(rest.lower())))
    unread = bool(_UNREAD_TARGET.search(_FILLER.sub(" ", _ALL_WORDS.sub(" ", rest_words))))
    result = _resolve(
        op, found, offerings, vendors, all_word=bool(_ALL_WORDS.search(norm)), known=known_ids, unread=unread
    )
    if isinstance(result, Action) and result.target_id is not None and _has_other_words(rest_words, found):
        return Ambiguous(
            f"다른 말이 섞여 있어 낱말표로 정하지 않았습니다. "
            f"'{_EXAMPLE_KO[result.op]}'처럼 대상과 동작만 쓰거나 메뉴에서 고르세요"
        )
    return result


def _has_other_words(rest_words: str, found: Iterable[str]) -> bool:
    """True when the sentence has a word besides the action word, the target and
    the plain particles, endings and fillers of ``_PLAIN_WORD``.

    ``rest_words`` is the lower-cased text with the action words blanked.
    """
    text = _VENDOR_RE.sub(" ", _OFFERING_RE.sub(" ", rest_words))
    for target in found:
        text = re.sub(r"(?<![a-z0-9])" + re.escape(target.lower()) + r"(?![0-9])", " ", text)
    return any(w and not _PLAIN_WORD.fullmatch(w) for w in _WORD_SPLIT.split(text))


def _check_known(op: Op, target: str, known: Collection[str] | None, scope: str | None) -> Interpretation:
    if known is not None and target not in known:
        return Ambiguous(f"{target}은(는) 지금 없는 id입니다. id를 확인하세요")
    return Action(op, target, scope)


def _resolve(
    op: Op,
    found: list[str],
    offerings: list[str],
    vendors: list[str],
    *,
    all_word: bool,
    known: Collection[str] | None,
    unread: bool = False,
) -> Interpretation:
    label = _LABEL_KO[op]
    allowed = _TARGET_KINDS.get(op, frozenset())
    wrong = [i for i in found if _kind(i) not in allowed]
    usable = [i for i in found if _kind(i) in allowed]

    if op in (Op.PAUSE, Op.POLICY_APPLY):
        if found or offerings or vendors:
            return Ambiguous(f"{label}에는 대상이 없습니다. 대상 없이 다시 쓰세요")
        return Action(op)

    if wrong:
        shapes = ", ".join(sorted(ids.format_id(k, 1) for k in allowed)) or "없음"
        return Ambiguous(f"{', '.join(wrong)}은(는) {label} 대상이 아닙니다 (받는 꼴: {shapes})")

    if op in (Op.STOP, Op.RESUME):
        targets = (
            [("card", t) for t in usable]
            + [("offering", o) for o in offerings]
            + [("vendor", v) for v in vendors]
        )
        if len(targets) > 1:
            return Ambiguous(
                "대상이 둘 이상입니다. 한 번에 하나만 하세요",
                tuple(Action(op, t, s) for s, t in targets),
            )
        if not targets:
            if unread:
                return Ambiguous(
                    f"{label} 대상을 읽지 못했습니다. id(C00001 같은 꼴), offering, 회사 이름을 확인하세요. "
                    "전체를 뜻했다면 아래에서 고르세요",
                    (Action(op, None, "all"),),
                )
            return Action(op, None, "all")
        if all_word:
            return Ambiguous(
                "전체와 대상이 함께 있습니다. 하나만 고르세요",
                (Action(op, None, "all"), Action(op, targets[0][1], targets[0][0])),
            )
        scope, target = targets[0]
        if scope == "card":
            return _check_known(op, target, known, scope)
        if scope == "vendor" and target not in VENDORS:
            return Ambiguous(f"{target}은(는) 아는 회사 이름이 아닙니다")
        if known is not None and scope == "offering" and target not in known:
            return Ambiguous(f"{target}은(는) 지금 없는 offering입니다")
        return Action(op, target, scope)

    # unhold, goal_cancel: exactly one id target
    if offerings or vendors:
        return Ambiguous(f"{label} 대상은 관리 프로그램 id입니다")
    if len(usable) > 1:
        return Ambiguous("대상이 둘 이상입니다. 한 번에 하나만 하세요", _candidates(op, usable))
    if not usable:
        shapes = ", ".join(sorted(ids.format_id(k, 1) for k in allowed))
        return Ambiguous(f"어느 것을 {label}할지 id({shapes} 같은 꼴)를 적어 주세요")
    return _check_known(op, usable[0], known, None)
