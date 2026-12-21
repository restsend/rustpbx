# Experimental native SIP text rooms

This branch adds an opt-in SIP text-conference focus implemented by RustPBX.
It uses a separate factory URI so the existing audio conference factory and
direct-message routing retain their existing behavior.

Set `RUSTPBX_TEXT_CONFERENCE_FACTORY=sip:chat-factory@your-local-domain` in
the PBX environment. Creation accepts an `application/resource-lists+xml` INVITE
or a UTF-8 `multipart/mixed` or `multipart/related` INVITE containing one
resource list. The outer body may use `Content-Encoding: deflate`.
Local authenticated members can send
UTF-8 text to the returned room URI. The focus fans out CPIM with the
authenticated sender identity and serves a conference-info snapshot. If the
configured reply-webhook extension belongs to the room, an @Laura mention
invokes the same webhook and distributes its response.

Set `RUSTPBX_TEXT_ROOMS_FILE=/app/data/text-rooms.json` to retain room
addresses, subjects, and membership across restarts. The parent directory must
exist and be writable. In Docker, put the file on a persistent mount. Use one
RustPBX process per file. Leave the variable unset for in-memory rooms.

This implementation has fixed membership and bounded room counts. Persistent
rooms store metadata. Offline message delivery, participant changes, and
GRUU-based device synchronization remain separate features.
