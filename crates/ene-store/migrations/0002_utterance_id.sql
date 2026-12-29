-- What the client made for a sentence (the utterance id) is the whole
-- idempotency key, so the separate client message id goes. One stored message
-- per utterance of the person: a resend is recognised after a restart too.
ALTER TABLE messages DROP COLUMN client_message_id;
CREATE UNIQUE INDEX messages_user_utterance ON messages (origin_utterance_id)
    WHERE speaker_kind = 'user';
