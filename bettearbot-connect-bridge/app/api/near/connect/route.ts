import { NextRequest, NextResponse } from 'next/server';
import { verifySignature } from '@/lib/near';
import { saveNearConnection } from '@/lib/db';
import { getSession } from '@/lib/session';

interface ConnectRequestBody {
  accountId: string;
  publicKey: string;
  signature: string;
  message: string;
  nonce: string;
}

const RECIPIENT = 'connect.intea.rs';
const RPC_URL = 'https://rpc.intea.rs/';

/** Anyone can sign a message with any key, so it has to be a full access key of the account */
async function isFullAccessKey(accountId: string, publicKey: string): Promise<boolean> {
  const response = await fetch(RPC_URL, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({
      jsonrpc: '2.0',
      id: 'dontcare',
      method: 'query',
      params: {
        request_type: 'view_access_key',
        finality: 'final',
        account_id: accountId,
        public_key: publicKey,
      },
    }),
  });
  const { result, error } = await response.json();
  if (error && !['UNKNOWN_ACCESS_KEY', 'UNKNOWN_ACCOUNT'].includes(error.cause?.name)) {
    throw new Error(`RPC error: ${JSON.stringify(error)}`);
  }
  return result?.permission === 'FullAccess';
}

export async function POST(request: NextRequest) {
  try {
    const body: ConnectRequestBody = await request.json();
    const { accountId, publicKey, signature, message, nonce } = body;

    if (!accountId || !publicKey || !signature || !message || !nonce) {
      return NextResponse.json({ error: 'Missing required parameters' }, { status: 400 });
    }

    const session = getSession(request);
    if (!session) {
      return NextResponse.json({ error: 'Invalid session' }, { status: 401 });
    }

    if (message != `Connect NEAR account to BettearBot Telegram user: ${session.userId}`) {
      return NextResponse.json({ error: 'Message does not match user ID' }, { status: 403 });
    }

    // Verify NEP-413 signature
    const nonceBuffer = Buffer.from(nonce, 'base64');
    const isValidSignature = verifySignature({
      publicKey,
      signature,
      message,
      nonce: new Uint8Array(nonceBuffer),
      recipient: RECIPIENT,
    });

    if (!isValidSignature) {
      return NextResponse.json({ error: 'Invalid NEAR signature' }, { status: 403 });
    }

    if (!(await isFullAccessKey(accountId, publicKey))) {
      return NextResponse.json(
        { error: 'Not a full access key of this account' },
        { status: 403 }
      );
    }

    await saveNearConnection(session.userId, accountId);

    return NextResponse.json({ success: true, accountId });
  } catch (error) {
    console.error('NEAR connect error:', error);
    return NextResponse.json({ error: 'Failed to connect NEAR account' }, { status: 500 });
  }
}
