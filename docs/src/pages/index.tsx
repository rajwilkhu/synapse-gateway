import type {ReactNode} from 'react';
import Layout from '@theme/Layout';
import {translate} from '@docusaurus/Translate';
import Hero from '@site/src/components/Hero';
import Planes from '@site/src/components/Planes';
import MultiTenancy from '@site/src/components/MultiTenancy';
import NativeFeatures from '@site/src/components/NativeFeatures';
import CompatStrip from '@site/src/components/CompatStrip';
import Architecture from '@site/src/components/Architecture';
import Community from '@site/src/components/Community';

export default function Home(): ReactNode {
  return (
    <Layout
      title={translate({id: 'home.meta.title', message: 'The gateway your agents call through'})}
      description={translate({
        id: 'home.meta.description',
        message:
          'One Rust binary: an LLM gateway, an MCP gateway and multi-tenant registry, verified agent identity, and identity-bound egress for sandboxed agent code.',
      })}>
      <Hero />
      <main>
        {/* Order is the argument: what it is (Planes), who owns what
            (MultiTenancy), then the LLM plane's own depth (NativeFeatures)
            and the request paths (Architecture). `Family` is gone — its three
            members are planes now, not adjacent projects. */}
        <Planes />
        <MultiTenancy />
        <NativeFeatures />
        <CompatStrip />
        <Architecture />
        <Community />
      </main>
    </Layout>
  );
}
