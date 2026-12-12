/**
 * Codes that establish a mutation's outcome when they answer a same-ID retry after an
 * earlier dispatch left the outcome unknown. A code belongs here only if the daemon returns
 * it solely from the receipt lookup or as a rejection it records in the receipt, so every
 * later dispatch with that operation ID gets the same answer.
 *
 * The API does not yet publish which codes meet that rule, and the daemon can return
 * `operation_conflict` for a replay whose node changed after the earlier attempt committed.
 * Until it does, the list is empty: after an unknown outcome only a 2xx establishes it, and
 * every refusal of a same-ID retry leaves the outcome unknown.
 */
export const establishingCodes: readonly string[] = [];
