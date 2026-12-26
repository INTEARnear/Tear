import { NextRequest, NextResponse } from 'next/server';
import { SESSION_COOKIE, parseSession } from '@/lib/session';

/** The bot links here, so that the token isn't in the URL of a page with third-party wallet code */
export async function GET(request: NextRequest) {
  const token = request.nextUrl.searchParams.get('token');

  const response = NextResponse.redirect(
    process.env.ENV === 'production' ? 'https://connect.intea.rs/' : 'http://localhost:3000/'
  );
  if (token && parseSession(token)) {
    response.cookies.set(SESSION_COOKIE, token, {
      httpOnly: true,
      secure: true,
      sameSite: 'lax',
    });
  } else {
    response.cookies.delete(SESSION_COOKIE);
  }

  return response;
}
