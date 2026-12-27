import { NextRequest, NextResponse } from 'next/server';
import { saveXConnection } from '@/lib/db';
import { getSession } from '@/lib/session';

interface XTokenResponse {
  access_token: string;
  token_type: string;
}

interface XUserResponse {
  data: {
    id: string;
    name: string;
    username: string;
  };
}

export async function GET(request: NextRequest) {
  const searchParams = request.nextUrl.searchParams;
  const code = searchParams.get('code');
  const state = searchParams.get('state');

  const codeVerifier = request.cookies.get('code_verifier')?.value;
  const savedState = request.cookies.get('oauth_state')?.value;
  const session = getSession(request);

  if (!code || !state || !codeVerifier || !savedState || !session) {
    if (!code) {
      console.error('Missing code parameter');
    }
    if (!state) {
      console.error('Missing state parameter');
    }
    if (!codeVerifier) {
      console.error('Missing code_verifier parameter');
    }
    if (!savedState) {
      console.error('Missing oauth_state parameter');
    }
    if (!session) {
      console.error('Missing or invalid session');
    }
    return new NextResponse('An error occurred. If you opened this page in Telegram browser, it might not work. Try copying the link from the bot to a regular browser.', { status: 400 });
  }

  if (state !== savedState) {
    return new NextResponse('Invalid state parameter', { status: 400 });
  }

  const clientId = process.env.X_CLIENT_ID;
  const clientSecret = process.env.X_CLIENT_SECRET;

  if (!clientId || !clientSecret) {
    return new NextResponse('Server misconfiguration', { status: 500 });
  }

  const callbackUrl = process.env.ENV === 'production' ? `https://connect.intea.rs/api/auth/callback` : `http://localhost:3000/api/auth/callback`;

  try {
    const tokenResponse = await fetch('https://api.x.com/2/oauth2/token', {
      method: 'POST',
      headers: {
        'Content-Type': 'application/x-www-form-urlencoded',
        Authorization: `Basic ${Buffer.from(`${clientId}:${clientSecret}`).toString('base64')}`,
      },
      body: new URLSearchParams({
        code,
        grant_type: 'authorization_code',
        redirect_uri: callbackUrl,
        code_verifier: codeVerifier,
      }),
    });

    if (!tokenResponse.ok) {
      const errorText = await tokenResponse.text();
      console.error('Token exchange failed:', errorText);
      return new NextResponse('Token exchange failed', { status: 500 });
    }

    const tokenData: XTokenResponse = await tokenResponse.json();

    const userResponse = await fetch('https://api.x.com/2/users/me', {
      headers: {
        Authorization: `Bearer ${tokenData.access_token}`,
      },
    });

    if (!userResponse.ok) {
      const errorText = await userResponse.text();
      console.error('User fetch failed:', errorText);
      return new NextResponse('Failed to fetch user data', { status: 500 });
    }

    const userData: XUserResponse = await userResponse.json();

    await saveXConnection(session.userId, userData.data.id);

    const response = NextResponse.redirect(
      process.env.ENV === 'production' ? 'https://connect.intea.rs/' : 'http://localhost:3000/'
    );

    response.cookies.delete('code_verifier');
    response.cookies.delete('oauth_state');

    return response;
  } catch (error) {
    console.error('OAuth callback error:', error);
    return new NextResponse('Authentication failed', { status: 500 });
  }
}
