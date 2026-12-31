import type {ReactNode} from 'react';
import Link from '@docusaurus/Link';
import Translate, {translate} from '@docusaurus/Translate';
import styles from '../NativeFeatures/styles.module.css';

type Point = {title: string; description: string; to: string};

/**
 * Multi-tenancy as a section rather than an adjective.
 *
 * The honesty constraint here is load-bearing and deliberate: the owning scope
 * on a registration is only an isolation boundary under
 * `SYNAPSE_AUTH_MODE=strict`, and the default is `disabled`, where the tenant
 * is read straight off an `x-synapse-tenant` header. The docs say so in a
 * warning admonition; this page must not contradict its own documentation, so
 * the qualifier is one of the three cards rather than small print under them.
 */
function points(): Point[] {
  return [
    {
      title: translate({id: 'home.tenancy.scopes.title', message: 'Three scopes, most specific first'}),
      description: translate({
        id: 'home.tenancy.scopes.description',
        message:
          'A server is owned by the fleet, a tenant, or a workspace. Resolving a name walks that chain and stops at the first row it finds, so a tenant’s own server wins over the operator’s of the same name — and deleting it blocks inheritance rather than falling back.',
      }),
      to: '/docs/synapse-family/mcp/registration/',
    },
    {
      title: translate({id: 'home.tenancy.byo.title', message: 'Bring your own MCP server'}),
      description: translate({
        id: 'home.tenancy.byo.description',
        message:
          'A tenant registers, updates, pauses and removes its own servers over a self-service API, with no operator editing config. Outbound credentials are write-only, never returned by any read route, and encryptable at rest with AES-256-GCM.',
      }),
      to: '/docs/synapse-family/mcp/registration/#self-service-registration',
    },
    {
      title: translate({id: 'home.tenancy.auth.title', message: 'A boundary only under strict auth'}),
      description: translate({
        id: 'home.tenancy.auth.description',
        message:
          'Stated plainly because it decides whether any of the above isolates anything: the owning scope is a real boundary under SYNAPSE_AUTH_MODE=strict, where it comes from a verified token. Under the default, disabled, it is read from a request header and is caller-asserted. Run strict if you rely on it.',
      }),
      to: '/docs/synapse-family/mcp/security/',
    },
  ];
}

export default function MultiTenancy(): ReactNode {
  return (
    <section className="sy-section">
      <div className="container">
        <p className="sy-eyebrow">
          <Translate id="home.tenancy.eyebrow">Multi-tenant at the core</Translate>
        </p>
        <h2 className="sy-section-title">
          <Translate id="home.tenancy.title">Every registration has an owner</Translate>
        </h2>
        <div className={styles.grid}>
          {points().map((point) => (
            <Link key={point.to} className="sy-card" to={point.to}>
              <h3>{point.title}</h3>
              <p>{point.description}</p>
            </Link>
          ))}
        </div>
      </div>
    </section>
  );
}
