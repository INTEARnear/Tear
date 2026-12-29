import { NextRequest, NextResponse } from 'next/server';
import { getConnection } from '@/lib/db';
import { getSession } from '@/lib/session';

export async function GET(request: NextRequest) {
  const session = getSession(request);
  if (!session) {
    return NextResponse.json({ error: 'Invalid session' }, { status: 401 });
  }

  const connection = await getConnection(session.userId);
  return NextResponse.json({
    userId: session.userId,
    name: session.name,
    isKnown: connection !== null,
    near: connection?.near_account_id ?? null,
  });
}
