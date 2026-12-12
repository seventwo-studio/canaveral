# Landing the draft stack

Decided by the owner on 10 December 2026 (CAN-9): M1 to M4 below were each
put to the owner as a separate question, and the owner chose the recommended
option every time. The hold now ends one wave at a time: no pull request in a
wave leaves draft until the owner has said yes to that wave.

The new core was built as a stack of draft pull requests that build on each
other. On 10 December 2026 there were 52 open drafts, all chained down to
#179, which is the only one based on `main`. Every fix low in the stack has
to be merged by hand into every branch above it, so the stack gets more
expensive the longer it stays open. This document sets when the hold ends and
in what order the stack lands.

Merging to `main` publishes nothing: releases run only from `v*` tags
(`release.yaml`), and a push to `main` runs checks only. A merged pull
request is therefore not a release and does not claim native acceptance.

## Decisions

| # | Question | Decision |
| --- | --- | --- |
| M1 | What must be true before a pull request merges | Independent review, green required checks, and a current "Not verified" list in its description. Native acceptance stays a phase milestone recorded in the documents, not a merge gate. |
| M2 | One at a time or combined | Bottom-up, one pull request at a time, in the order below. The existing pull requests stay the review units; none is combined. |
| M3 | Older drafts this run did not touch | They land in wave 3 under the same gate, once their parent has landed. None is closed without the owner's yes. |
| M4 | Who merges | An agent, after the owner says yes to one wave as listed here. The agent stops at the first pull request that fails the gate and reports. |

Why:

- **M1.** The phase proofs in the [architecture](architecture.md#build-order)
  need several lines of the stack together on several machines, so requiring
  separate-machine acceptance before the first merge would keep the whole
  stack open until phase 1 is proven. `main` releases nothing on merge, and
  [AGENTS.md](../AGENTS.md) already says fixture coverage does not establish
  native acceptance, so a merge makes no claim it cannot keep.
- **M2.** #214 already joins 25 of the other drafts into one branch, and #225 is about 200,000
  changed lines on top of `main`. A combined pull request of that size cannot
  be reviewed, and squash-merging each pull request keeps one Conventional
  Commit per feature on `main`, which keeps it bisectable.
- **M4.** 52 separate questions would hold the stack as long as the hold
  does. One yes per wave keeps the owner deciding what reaches `main` while
  the mechanical work runs without waiting.

## Order

Within a wave, a pull request lands only after its base has landed.

**Wave 1: foundation and the integrated control line (28).** #214 joins the
others, so it lands after all of them and #225 after it. #208 lands here
because #216 builds on it.

#179, #180, #181, #184, #186, #196, #200, #188, #185, #189, #187, #190, #191,
#193, #195, #194, #198, #201, #208, #204, #203, #216, #210, #221, #217, #220,
#214, #225

Failing checks to fix or rerun first, as of 10 December: #181 and #208
(TypeScript test shard 2), #214 (Linux mesh wire), #220 and #221 (Foundation
on Linux and macOS).

**Wave 2: the host line (6).** #226, #227, #229, #232, #228, #230.

#226 and #230 conflict with their bases. #227 and #228 fail the squash title
check. #226 and #228 have their own acceptance issues, which M1 does not
require to be closed but whose state goes in the "Not verified" list.

**Wave 3: the other branches (18).** #182, #183, #192, #209, #215, #197,
#199, #205, #211, #223, #207, #222, #231, #212, #218, #213, #219, #206.

#206 still targets `feat/store-membership-safety`, whose pull request (#202)
was merged into `feat/control-replication`; it is retargeted to `main` once
wave 1 has landed. #207, #209, #215, #222, #223 and #231 have failing checks.
#215 changes CI itself and fails broadly.

## How a pull request lands

1. Check the gate (M1) and run the merge check against other open work.
2. Mark it ready and squash-merge it. Its title is the commit subject on
   `main` and must pass the title check.
3. GitHub deletes the merged branch and retargets each child pull request to
   `main`. In each child, merge `main` into the branch rather than rebasing,
   so nothing is force-pushed; the squash merge of the child removes the
   merge commit again. Give the merge a Conventional message, such as
   `chore: merge main into <branch>`, because the PR message check reads every
   commit ([commits and pull requests](../CONTRIBUTING.md#commits-and-pull-requests)).
   Resolve conflicts there and push.
4. Wait for the child's checks before it lands in turn.
