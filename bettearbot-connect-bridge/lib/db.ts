import { getStore } from '@netlify/blobs';

/** Strongly consistent, so that the page and the bot see a new connection right away */
function store(name: 'connections' | 'pnl-records') {
  return getStore({ name, consistency: 'strong', fetch: fetchWithTimeout });
}

/**
 * Without a signal, Next.js clones each response, and then @netlify/blobs never finishes getting a
 * key that doesn't exist
 */
const fetchWithTimeout: typeof fetch = (url, options) =>
  fetch(url, { ...options, cache: 'no-store', signal: AbortSignal.timeout(10_000) });

export interface Connection {
  x_user_id: string | null;
  near_account_id: string | null;
}

/** `null` if the user has never connected an account here */
export async function getConnection(telegramUserId: string): Promise<Connection | null> {
  return await store('connections').get(telegramUserId, { type: 'json' });
}

export async function saveXConnection(telegramUserId: string, xUserId: string): Promise<void> {
  const connection = await getConnection(telegramUserId);
  await saveConnection(telegramUserId, {
    x_user_id: xUserId,
    near_account_id: connection?.near_account_id ?? null,
  });
}

export async function saveNearConnection(
  telegramUserId: string,
  nearAccountId: string
): Promise<void> {
  const connection = await getConnection(telegramUserId);
  await saveConnection(telegramUserId, {
    x_user_id: connection?.x_user_id ?? null,
    near_account_id: nearAccountId,
  });
}

export async function deleteXConnection(telegramUserId: string): Promise<void> {
  const connection = await getConnection(telegramUserId);
  if (connection) {
    await saveConnection(telegramUserId, { ...connection, x_user_id: null });
  }
}

export async function deleteNearConnection(telegramUserId: string): Promise<void> {
  const connection = await getConnection(telegramUserId);
  if (connection) {
    await saveConnection(telegramUserId, { ...connection, near_account_id: null });
  }
}

async function saveConnection(telegramUserId: string, connection: Connection): Promise<void> {
  await store('connections').setJSON(telegramUserId, connection);
}

export interface PnlRecord {
  id: string;
  timestamp: string;
  address: string;
  telegram_username: string | null;
  token_id: string;
  price_open: number;
  price_close: number;
}

export async function savePnlRecord(record: PnlRecord): Promise<void> {
  await store('pnl-records').setJSON(record.id, record);
}

export async function getPnlRecord(id: string): Promise<PnlRecord | null> {
  return await store('pnl-records').get(id, { type: 'json' });
}
