# Standalone SIP MESSAGE reply webhook

The optional webhook route handles authenticated text messages addressed to one configured local numeric SIP extension. Set both environment variables on the RustPBX process:

- `RUSTPBX_MESSAGE_EXTENSION`: the numeric extension receiving messages.
- `RUSTPBX_MESSAGE_WEBHOOK`: an HTTP URL on 127.0.0.1, for example `http://127.0.0.1:19092/reply`.

The webhook receives JSON containing `text` and returns a UTF-8 text response (maximum 1,400 bytes). RustPBX sends that reply as a separate SIP MESSAGE from the configured extension to the authenticated sender's registered AOR. Only plain text or text/plain CPIM messages are handled. The handler supports four concurrent requests, a 20-second HTTP timeout and a 4,096-byte inbound limit.

The route is disabled unless both settings are valid. The webhook must be reachable on the PBX's loopback network namespace. An accepted SIP request is acknowledged before the webhook runs, so that a slow reply does not hold the SIP transaction open. A failed webhook or offline recipient is logged. No message history or native group chat is provided.
