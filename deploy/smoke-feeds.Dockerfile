FROM mcr.microsoft.com/playwright:v1.58.2-noble@sha256:6446946a1d9fd62d9ae501312a2d76a43ee688542b21622056a372959b65d63d
WORKDIR /smoke
RUN corepack pnpm@12.26.0 add --save-exact --ignore-scripts playwright-core@1.58.2
COPY smoke-feeds.cjs ./
USER 10001:10001
CMD ["node", "smoke-feeds.cjs"]
