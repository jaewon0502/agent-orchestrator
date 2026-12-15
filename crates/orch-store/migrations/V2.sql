ALTER TABLE verdicts ADD COLUMN content_id TEXT;
CREATE INDEX verdicts_card_content ON verdicts(card_id, content_id);
