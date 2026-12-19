# Friends / 好友

For a private conversation between two people, sign in and open Friends
(Web `/friends`). Even teammates need an accepted friendship. Its hidden
two-person team stays out of Teams and team limits.

## Find someone

- In **Profile settings** set a display name and optionally a username
  (3–24 letters, digits or underscores, changeable once set but cannot be
  cleared). **Let people find me by username** allows exact matches.
  **Let people find me by part of my username** separately enables partial
  matches. **Let people find me by email** applies to verified addresses.
- Under **Add friend** → **Find someone**, enter at least three username
  characters, with or without @, and select the intended result. For email
  enter the full address. Add an optional note and send the request. If the
  other person has already requested you, accept it instead.
- For a current teammate, open the team switcher → **Team members & settings**
  → **Members** → the member → **View profile** → **Add friend**.
  Shared membership supplies the lookup, even if search is off.
- Under **My friend link**, create a link if necessary and copy or share it
  with the intended person. Anyone who opens it and confirms becomes a
  friend immediately, without your approval. **Reset link** invalidates the
  old link. **Turn off link** disables this route until you create one.
- For **No match found**, check the exact username or ask for a link.
  Hidden, blocked, unknown and self lookups can look alike.

## Requests, chats and blocking

In **Friend requests**, accept or decline under **Received**, or cancel under
**Sent**. If the request changed, refresh and act on its current version.
Select a friend → **Open chat**. Reply, edit and recall follow
[Teams](teams.md). Removing or blocking ends the friendship and removes the
chat for both people. Blocking also prevents discovery and new requests until
you unblock in **Blocked people**. Unblocking does not restore the friendship.

The service allows 500 friends per account, 50 outgoing pending requests,
80 characters for a display name and 200 for a note. Username search allows
60 searches per minute. Exact lookups and the combined request, link-add and
team-invitation actions each have a separate 30 per 10 minute limit. Respect
the displayed retry time.

## Shared Bots and team invitations

In the friend chat open **Shared Bots**. On the hosting Desktop, choose
**Share a Bot with** the friend, review the role, resources and costs, then
confirm the publication. The Bot runs on the maintainer's host. Its maintainer
can read conversations with it. A friendship has one Bot DM per shared Bot
and no groups or channels. **Stop sharing** blocks new requests and keeps
history. Removing or blocking the friend ends those Bot chats. See [Bots](bots.md).

An owner or admin with invite duties opens **Manage team** → **Invites**
→ **Invite friends**.
The friend can Join or Dismiss under **Team invitations**. Joining makes
them a member. Each friend can hold 20 live invitations. Renewing a live
invitation refreshes the same offer. An offer expires after seven days and
requires a current friendship and inviter authority at acceptance.

Friendship grants no device, file or app access. Give UI steps unless the
current caller actually offers the requested action.

Check `packages/teams/{AddFriendView,FriendProfileSettings,FriendChatView,FriendBotsPanel}.tsx`,
`packages/teams/friends.ts` and `apps/firebase/src/friends.mjs`.
