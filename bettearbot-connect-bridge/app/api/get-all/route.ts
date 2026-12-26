import { NextRequest, NextResponse } from 'next/server';
import { verifyEd25519Signature } from '@/lib/crypto';
import { getAllConnections } from '@/lib/db';

const MAX_REQUEST_AGE_MS = 60_000;

export async function GET(request: NextRequest) {
  const timestamp = request.headers.get('x-timestamp');
  const signature = request.headers.get('x-signature');

  if (!timestamp || !signature) {
    return NextResponse.json({ error: 'Missing timestamp or signature' }, { status: 400 });
  }

  const isRecent = Math.abs(Date.now() - Number(timestamp)) < MAX_REQUEST_AGE_MS;
  if (!isRecent) {
    return NextResponse.json({ error: 'Request expired' }, { status: 401 });
  }

  const publicKey = process.env.PUBLIC_KEY;
  if (!publicKey) {
    return NextResponse.json({ error: 'Server misconfiguration' }, { status: 500 });
  }

  const isValid = verifyEd25519Signature(publicKey, `get_all,${timestamp}`, signature);
  if (!isValid) {
    return NextResponse.json({ error: 'Invalid signature' }, { status: 401 });
  }

  const connections = getAllConnections();
  const result = connections.map((conn) => ({
    user_id: conn.telegram_user_id,
    x: conn.x_user_id,
    near: conn.near_account_id,
  }));

  return NextResponse.json(result);
}

