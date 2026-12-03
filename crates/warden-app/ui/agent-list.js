// The agent tab list's pure logic: a row's title, a tab row's attention, where a dragged row
// drops, and how the All Agents list groups its rows and routes their ops. Rows are `AgentRowDto`s (`warden:agents`). Loaded by index.html as a classic script
// ahead of its controller, and by tests/agent-list.test.js in a `vm` context. Classic scripts share
// the page's global scope with chrome-core.js, so every name here carries the `agent` prefix.

// Whether row `r` needs you: blocked, or with a finish you haven't seen.
const agentNeedsYou = (r) => r.state === "blocked" || !!r.unseen;

// Whether list `dto` is the All Agents list (`AgentListDto.allAgents`), whose rows each name their
// `project` and `record`.
const agentIsAll = (dto) => !!dto.allAgents;

// The All Agents list's project headings, in its `projects` order, each with its rows.
function agentGroupsForAll(dto) {
  return dto.projects.map((p) => ({ ...p, rows: dto.rows.filter((r) => r.project === p.project) }));
}

// The tab and record an op on row `r` of list `dto` acts on: an All Agents row's own project's.
function agentOpTarget(dto, r) {
  return r.project != null ? { tabId: r.project, recordId: r.record } : { tabId: dto.tabId, recordId: r.id };
}

// Why list `dto`'s rows can't be dragged, else `null`: All Agents orders each project as its own list.
const agentDragReason = (dto) => (agentIsAll(dto) ? "Reorder agents in their project" : null);
const agentAllowsDrag = (dto) => agentDragReason(dto) === null;

// Why a row of list `dto` can't change group, else `null`: groups are each project's own.
const agentGroupReason = (dto) => (agentIsAll(dto) ? "Open the agent's project for this" : null);

// Why list `dto`'s `+` can't open an agent tab, else `null`: All Agents' open from their project's heading.
const agentNewReason = (dto) => (agentIsAll(dto) ? "Use + beside a project" : null);

// The All Agents selection: `shown` is highlighted, `snap` is the latest snapshot's
// `agents_selected`, and `pending` a clicked key whose `all_agents_select` hasn't answered. While
// one is pending, a snapshot naming another key (one sent before the click landed) moves nothing;
// a refused select falls back to the snapshot's key.
const agentAllSelInit = { shown: null, snap: null, pending: null };
function agentAllSelStep(s, ev) {
  if (ev.kind === "snapshot") {
    if (s.pending !== null && ev.key !== s.pending) return { ...s, snap: ev.key };
    return { shown: ev.key, snap: ev.key, pending: null };
  }
  if (ev.kind === "select") return { ...s, shown: ev.key, pending: ev.key };
  // "settled": `ev.ok` is whether the select for `ev.key` went through.
  if (s.pending !== ev.key) return s;
  return ev.ok ? { ...s, pending: null } : { ...s, shown: s.snap, pending: null };
}

// The All Agents row's attention, as chrome-core takes it: how many agents need you, else none.
function agentAllAttention(rows) {
  const n = rows.filter(agentNeedsYou).length;
  return n || null;
}

// An agent's title, in its row and the summary alike: a name the user gave it, else the
// conversation's topic, else its window's name (the terminal title the program set).
function agentTitle(r) {
  return r.renamed ? r.name : r.topic || r.name;
}

// A tab row's attention, as chrome-core takes it, from its agent list's `rows` and whether a bell
// is unread there (`badged`): a padlock while an agent waits on a permission, else the dot while
// one needs you or the bell is unread, else none.
function agentTabAttention(rows, badged) {
  const needy = rows.filter(agentNeedsYou);
  if (needy.some((r) => r.state === "blocked" && r.blockedKind === "permission")) return "lock";
  return needy.length || badged ? true : null;
}

// Row `id`'s parents in `rows`, nearest first; bounded by the row count, as a tampered lineage
// can loop.
function agentAncestors(rows, id) {
  const parentOf = (x) => rows.find((r) => r.id === x)?.parent ?? null;
  const up = [];
  for (let p = parentOf(id); p && up.length < rows.length; p = parentOf(p)) up.push(p);
  return up;
}

// Where row `dragId` dropped on row `rowId` lands — on its lower half when `after`. `shown` is the
// ids of the rows drawn outside the Asleep and Cold Cache groups, in list order. A drop's index
// counts its siblings in the store (`rows`), those groups' too, though they are drawn apart. `null` for
// no drop: on itself or its own fork, or a row the list no longer holds. Otherwise
// `{ reorder: true, index }` (among its own source's other forks) or `{ group, index }` (a
// top-level tab, before or after a whole family; on a fork, after that fork's family), with
// `mark`, the id of the row the drop mark goes on, and `cls`, the mark's side.
function agentDropOnRow(rows, dragId, rowId, after, shown) {
  const target = rows.find((r) => r.id === rowId);
  if (!target) return null;
  const ancestors = (id) => agentAncestors(rows, id);
  if (rowId === dragId || ancestors(rowId).includes(dragId)) return null;
  const drawn = shown.filter((id) => id !== dragId);
  const sibs = (pred) => rows.filter((x) => x.id !== dragId && pred(x)).map((x) => x.id);
  const rootOf = (id) => ancestors(id).pop() ?? id;
  // A drop after a row lands after its forks too, so the mark goes under the last of them.
  const lastOf = (id) => drawn.filter((x) => x === id || ancestors(x).includes(id)).pop();
  const mark = (id) => (after ? { mark: lastOf(id), cls: "drop-after" } : { mark: id, cls: "drop-before" });
  const parent = rows.find((r) => r.id === dragId)?.parent ?? null;
  if (parent && target.parent === parent) {
    const peers = sibs((x) => x.parent === parent);
    return { reorder: true, index: peers.indexOf(rowId) + (after ? 1 : 0), ...mark(rowId) };
  }
  const root = drawn.find((x) => x === rootOf(rowId));
  if (!root) return null; // the list changed under the drag
  const group = target.group || null;
  const peers = sibs((x) => !x.parent && (x.group || null) === group);
  if (rowId === root) return { group, index: peers.indexOf(rowId) + (after ? 1 : 0), ...mark(rowId) };
  return { group, index: peers.indexOf(root) + 1, mark: lastOf(root), cls: "drop-after" };
}

// Where a group dragged to `y` lands among the other groups, `blocks` (each `{ name, top,
// bottom }`, its header and rows, in list order): `{ index, mark, cls }`, the index among them
// past every block whose middle is above `y`, and the mark before the block it goes ahead of, or
// after the last. `null` with no other group.
function agentGroupDrop(blocks, y) {
  if (!blocks.length) return null;
  const index = blocks.filter((b) => (b.top + b.bottom) / 2 < y).length;
  return index < blocks.length
    ? { index, mark: blocks[index].name, cls: "drop-before" }
    : { index, mark: blocks[index - 1].name, cls: "drop-after" };
}

// Whether a row of `rows` had its prompt cache go cold (`cache`, epoch seconds) after `since`, when
// the list was built, and by `now`: the list's Cold Cache group is then stale and is pulled again.
const agentColdDue = (rows, since, now) => rows.some((r) => r.cache && r.cache > since && r.cache <= now);
