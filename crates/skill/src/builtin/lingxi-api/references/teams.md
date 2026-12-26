# Teams, channels, chats and messages

Sign in and open Teams (Web `/teams`). On Desktop and Web use the team
switcher to select a team or open **Team members & settings** (团队成员与设置).
Members and the channel directory appear there. **Manage team** (管理团队)
opens additional controls for the owner and admins with duties. Mobile
layout can differ.

## Choose the conversation

| Goal | Where to start |
| --- | --- |
| Talk to the personal assistant | **New Chat** in the main workspace |
| Message one person privately | Open **Friends** → the person → **Open chat**. For a teammate, use **Members** → the member → **View profile** → **Add friend** and wait for acceptance. Ordinary teams cannot create human DMs (`FRIEND_REQUIRED`). See [Friends](friends.md). |
| Start a group | **Group chats** → + → **New group**. Pick people and/or available Bots, then **Create group**. Give the group a name if you chose only Bots. Choosing one teammate here still creates a group. |
| Create a channel | **Channels** → + → **New channel**. Enter a name, choose the participants and any Bots, then **Create channel**. |
| Join a channel | Under team settings open **Team channel directory** or follow the channel invite. Join the team first. Use **Join channel** or **Request to join** according to admission policy. Invite-only channels need an invite. A pending request gives no access. |
| Message a Bot | **Bot chats** → + → **Message a Bot**. Pick a usable Bot, then start, open or choose **New chat**. A Bot DM addresses its Bot automatically. |

The channel's settings govern directory visibility, approval, member duties
and posting. In post mode, starting a post and replying can have different
permissions. If the composer is unavailable, check current membership, the
channel mode and who may post or reply.

## Send and follow a message

Open the intended conversation, type or attach files, wait for uploads and
choose Send. In an ordinary Web/Desktop chat Enter sends and Shift+Enter adds
a line. Reply quotes a message. Use Edit or Recall on your own ordinary
messages. Decisions are immutable. Visualizations and restricted replies
cannot be edited. Recall leaves **Message recalled**. Cached copies may
remain on devices.

PNG, JPEG, PDF and plain text are supported. Channels, human DMs and Bot DMs
also accept WAV and MP4 where offered. Limits are 5 files per message,
10 MiB per file and 20 MiB total. ZIP is unsupported. Web/Desktop retries
transient failures. Reconnect and check the original entry before using Retry.
For `STALE_CHANNEL_MEMBERSHIP`, refresh the channel and verify current access
before sending. A previous membership's upload cannot be reused.
A pending send, a delivered message and a completed Bot task are separate.

## Which Bot replies

- For an explicit request in a group or channel, type @ and select the
  participating Bot(s). Send a new message. Edits and @ text in a Bot's
  answer do not start a Bot task.
- For replies without @, check the Bot under **Manage team** → **Bots**
  if available, or ask its maintainer to check the publication. Look
  for **Can answer on its own in chats that turn it on**. The maintainer
  needs [Desktop Decision](configuration.md) and a publication with **Let
  the Bot decide when to answer** and a UTC daily limit. The team directory
  shows published Bots. It has no setup wizard for enabling that option.
  The personal Bot's Auto-reply preferences alone cannot enable it.
- A participant opens **Bots that answer on their own** (自主回复的 Bot)
  in the group or Bot DM header. In a channel open **Channel settings**
  (频道设置) → **Bots**, under **Manage channel** if shown there.
  Read the disclosure about sending new messages to the maintainer's
  configured services, select the participating Bot and save. If absent,
  check participation and publication eligibility with the maintainer.
- For an ordinary group or channel message, eligible Bots can stay silent.
  A reply round selects up to the conversation limit (1 by default, 1–5).
  Mentions of people alone stay quiet unless the chat opts in. A Bot DM
  already makes a request. Enabling judgment there lets the Bot skip replies
  such as acknowledgements. Friend chats lack this control.
- An explicitly requested Bot whose host is offline can queue for up to
  24 hours in a group or channel. Bot DMs and hosted services reject new
  requests while offline. Check the task card for expiry, waiting input or
  approval. Maintainers can check **Auto-reply log** and **Replies waiting**
  where available.

Use **Message Bot** when allowed. For sharing and delegation see
[Bots](bots.md). **What Bots can use in this chat** narrows published
resources. For a shared Bot table, use **Data permissions** in the
conversation details or card menu. In a channel only the team owner can
approve each table and choose view-only or shared editing. For a Bot DM,
ownership belongs to the requester. See [Datasets](datasets.md).
For `/schedule` in a Bot DM or channel see [Automation](automation.md).

## Team roles and invitations

- From the switcher, **Create a team** makes you owner. Under **Manage team**
  → **Members & roles**, the owner can **Edit duties** or **Make owner**. The former
  owner becomes an admin with duties cleared. Hand over ownership before
  leaving. **Delete team** ends everyone's access. Integrations submitting
  `handOver` need the current owner's `expectedDutyRevision`, the recipient's
  membership generation and a unique `requestId` retained for retries.
- The owner and admins with invite duties can use **Invites** → **Create
  invite link** or **Invite friends**. Only the owner can choose admin for
  a link. Managing members, managing invites, editing the profile and
  assigning channel duties are separate rights. An admin with member
  management can remove ordinary members.
- Open a link or use **Join a team**, paste the link or 32-character code,
  review and confirm. Links allow 1–50 uses and expire in 1 hour to 7 days.
  Replace expired, revoked or exhausted invites. Limits are 200 members per
  team and 20 teams per person. Friends do not count toward them.

The platform can read messages. A Bot's maintainer can read conversations
including that Bot. Membership alone grants neither all channel access nor
Remote Control. Use a Teams tool only if exposed and check its receipt.

Check `packages/teams/{TeamSidebar,TeamProfilePanel,NewConversationDialog,TeamSettingsPage,ChannelManagement,AutoReplyDialog}.tsx`,
`packages/teams/{channel-settings,attachments}.ts` and
`apps/firebase/src/{teams,team-conversations,team-messages,shared-bots,reply-rounds}.mjs`.
