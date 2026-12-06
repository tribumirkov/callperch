ALTER TABLE captures ADD COLUMN stt_model TEXT;
ALTER TABLE captures ADD COLUMN stt_revision TEXT;

-- Earlier accepted jobs could only use the original OpenAI Realtime settings.
UPDATE captures SET stt_model = 'gpt-live-transcribe', stt_revision = 'openai-realtime-v1'
WHERE state != 'revoked';

PRAGMA user_version = 6;
