// The order of one conversation's messages: confirmed ones by id, then
// whatever hasn't been sent yet.

/**
 * Put a confirmed message in its place. Echoes from different connections can
 * arrive out of order, and a retry can echo a message that is already here.
 * `nonce` names the unsent copy it replaces, if it is ours.
 */
export function place(messages, message, nonce = null) {
  const rest = messages.filter((m) => !(nonce && m.nonce === nonce) && (m.state || m.id !== message.id));
  let at = rest.findIndex((m) => m.state);
  if (at < 0) at = rest.length;
  while (at > 0 && rest[at - 1].id > message.id) at--;
  rest.splice(at, 0, message);
  return rest;
}
