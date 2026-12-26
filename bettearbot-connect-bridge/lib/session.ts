import { NextRequest } from 'next/server';
import { verifyEd25519Signature } from '@/lib/crypto';

export const SESSION_COOKIE = 'session';

export interface Session {
  userId: string;
  name: string;
}

/** The bot makes tokens as base64 of `signature,connect,userId,expirationTimestamp,name` */
export function parseSession(token: string): Session | null {
  const publicKey = process.env.PUBLIC_KEY;
  if (!publicKey) {
    throw new Error('PUBLIC_KEY is not set');
  }

  const decoded = Buffer.from(token, 'base64').toString('utf-8');
  const [signature, purpose, userId, expirationTimestamp, ...name] = decoded.split(',');
  const signedData = decoded.slice(signature.length + 1);
  const isExpired = !(Number(expirationTimestamp) * 1000 > Date.now());
  if (
    purpose !== 'connect' ||
    isExpired ||
    !verifyEd25519Signature(publicKey, signedData, signature)
  ) {
    return null;
  }

  return { userId, name: name.join(',') };
}

export function getSession(request: NextRequest): Session | null {
  const token = request.cookies.get(SESSION_COOKIE)?.value;
  return token ? parseSession(token) : null;
}
