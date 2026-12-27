# BettearBot Connect Bridge

Connects X and NEAR accounts to the bot. It runs on Netlify, and stores everything in Netlify Blobs.

- On Netlify, set the variables from `env.example`, and `ENV` to `production`.
- To run it locally, use `npx netlify dev`, as `next dev` alone doesn't have Netlify Blobs.
