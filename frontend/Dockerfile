# syntax=docker/dockerfile:1

FROM node:22-alpine AS base

ENV PNPM_HOME="/pnpm"
ENV PATH="$PNPM_HOME:$PATH"
ENV COREPACK_HOME="/corepack"

WORKDIR /app

# Install the pnpm version pinned in package.json once, in its own layer,
# instead of corepack downloading it lazily on every dependency install.
COPY package.json ./
RUN corepack enable && corepack install

FROM base AS deps

COPY pnpm-lock.yaml pnpm-workspace.yaml ./
RUN --mount=type=cache,id=pnpm-store,target=/pnpm/store \
    pnpm config set store-dir /pnpm/store \
    && pnpm install --frozen-lockfile

FROM deps AS builder

COPY . .
RUN pnpm build

FROM node:22-alpine AS runner

WORKDIR /app

ENV NODE_ENV=production
ENV HOST=0.0.0.0
ENV PORT=3000

EXPOSE 3000

COPY --from=builder /app/.output ./.output

CMD ["node", ".output/server/index.mjs"]
