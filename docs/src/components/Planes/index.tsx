import type {ReactNode} from 'react';
import Link from '@docusaurus/Link';
import Translate, {translate} from '@docusaurus/Translate';
import styles from '../NativeFeatures/styles.module.css';

type Plane = {title: string; description: string; to: string};

/**
 * The four capability planes one Synapse binary serves.
 *
 * This replaces the former `Family` component, whose eyebrow ("The Synapse
 * family") and title ("More than a gateway") framed MCP, A2A and the proxy as
 * adjacent projects rather than as the product. They are served by the same
 * binary, on the same listener, behind the same `GatewayAuth`.
 *
 * A2A is deliberately not a fifth plane — see the closing line below. It is a
 * substantial capability, but it was not part of the positioning this page is
 * being rebuilt for, and a five-item list reads as a feature dump rather than
 * a claim.
 */
function planes(): Plane[] {
  return [
    {
      title: translate({id: 'home.planes.llm.title', message: 'LLM gateway'}),
      description: translate({
        id: 'home.planes.llm.description',
        message:
          'OpenAI, Gemini and UHP on the outside; native Vertex AI, Jev routing and input/output guardrails on the inside. No lowest-common-denominator adapters.',
      }),
      to: '/docs/overview/architecture/',
    },
    {
      title: translate({id: 'home.planes.mcp.title', message: 'MCP gateway and registry'}),
      description: translate({
        id: 'home.planes.mcp.description',
        message:
          'Route tool calls to registered MCP servers, and let each tenant register its own. Scoped per fleet, tenant and workspace, resolved most-specific-first, with outbound credentials encryptable at rest.',
      }),
      to: '/docs/synapse-family/mcp/registration/',
    },
    {
      title: translate({id: 'home.planes.identity.title', message: 'Agent identity'}),
      description: translate({
        id: 'home.planes.identity.description',
        message:
          'SPIFFE, DPoP and OIDC at the edge. The verified caller becomes a tenant attribution the gateway injects downstream, so a tool server sees who is calling rather than taking its word for it.',
      }),
      to: '/docs/synapse-family/mcp/identity-injection/',
    },
    {
      title: translate({id: 'home.planes.egress.title', message: 'Identity-bound egress'}),
      description: translate({
        id: 'home.planes.egress.description',
        message:
          'Sandboxed agent code calls out through a proxy that stamps an identity it cannot choose — and strips any the caller tried to send. Bound once by your control plane, applied to every forwarded request.',
      }),
      to: '/docs/synapse-family/proxy/overview/',
    },
  ];
}

export default function Planes(): ReactNode {
  return (
    <section className="sy-section sy-section--alt">
      <div className="container">
        <p className="sy-eyebrow">
          <Translate id="home.planes.eyebrow">One binary, four planes</Translate>
        </p>
        <h2 className="sy-section-title">
          <Translate id="home.planes.title">Models, tools, and the identity between them</Translate>
        </h2>
        <div className={styles.grid}>
          {planes().map((plane) => (
            <Link key={plane.to} className="sy-card" to={plane.to}>
              <h3>{plane.title}</h3>
              <p>{plane.description}</p>
            </Link>
          ))}
        </div>
        <p className="sy-section-lead">
          <Translate id="home.planes.also">
            Also served by the same binary: an A2A agent registry with durable, resumable tasks and
            human-in-the-loop gates.
          </Translate>{' '}
          <Link to="/docs/synapse-family/a2a/overview/">
            <Translate id="home.planes.also.link">See A2A →</Translate>
          </Link>
        </p>
      </div>
    </section>
  );
}
