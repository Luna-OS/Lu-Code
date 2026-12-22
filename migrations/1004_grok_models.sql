-- luCode – das offizielle Grok-CLI von xAI kennt die Modelle des früheren CLIs nicht mehr und bricht
-- damit ab: gespeicherte Auswahl auf „Standard“ (Vorgabe des CLIs) setzen.
UPDATE agent_accounts SET default_model = ''
WHERE kind = 'grok' AND default_model IN ('grok-code-fast-1', 'grok-4-1-fast-reasoning', 'grok-4-latest');
UPDATE threads SET model = ''
WHERE agent_kind = 'grok' AND model IN ('grok-code-fast-1', 'grok-4-1-fast-reasoning', 'grok-4-latest');
UPDATE bots SET model = ''
WHERE agent_kind = 'grok' AND model IN ('grok-code-fast-1', 'grok-4-1-fast-reasoning', 'grok-4-latest');
