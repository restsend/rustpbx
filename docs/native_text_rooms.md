# Experimental native SIP text rooms

This branch adds an opt-in SIP text-conference focus implemented by RustPBX.
It uses a separate factory URI so the existing audio conference factory and
direct-message routing retain their existing behavior.

Set `RUSTPBX_TEXT_CONFERENCE_FACTORY=sip:chat-factory@your-local-domain` in
the PBX environment. Creation currently accepts a plain
`application/resource-lists+xml` INVITE. Local authenticated members can send
UTF-8 text to the returned room URI. The focus fans out CPIM with the
authenticated sender identity and serves a conference-info snapshot. If the
configured reply-webhook extension belongs to the room, an @Laura mention
invokes the same webhook and distributes its response.

This implementation is experimental. Rooms are held in memory with fixed
membership and bounded counts. Encrypted messaging, durable/offline delivery,
multipart/compressed invitation bodies, GRUU/device capability negotiation,
membership changes and interoperability with the Linphone group UI still need
validation and implementation. Keep the factory disabled on a production
deployment until those client flows are tested.
