-- luCode – eigene MCP-Server des Benutzers (Einstellungen → MCP-Server): die eingefügte
-- `mcpServers`-Konfiguration (JSON wie bei Claude Desktop). Jeder Lauf des Benutzers – Agenten,
-- Subagenten und Bots – bekommt diese Server zusätzlich zu lucode und den Git-Plattformen.
ALTER TABLE users ADD COLUMN mcp_servers TEXT NOT NULL DEFAULT '';
