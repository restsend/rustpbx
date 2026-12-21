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

The authenticated creator is the room admin. The admin can add or remove local
SIP members using REFER. Conference subscriptions receive updated member lists.
Older snapshots without a recorded creator keep their members and have no admin.

Rooms keep the last 32 accepted group messages for replay when a member
subscribes again. RustPBX tracks acknowledgments per receiving device using
its registered SIP instance ID when present, with the contact URI as a fallback.
Configure the room file to retain pending messages across server restarts.
Devices must know the room address to subscribe and request replay.
