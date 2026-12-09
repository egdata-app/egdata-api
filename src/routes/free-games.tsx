import { Blob } from "node:buffer";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { Resvg } from "@resvg/resvg-js";
import { Hono } from "hono";
import { getCookie } from "hono/cookie";
/** @jsxImportSource react */
import React from "react";
import satori from "satori";
import { opensearch } from "../clients/opensearch.js";
import client from "../clients/response-cache.js";
import { db } from "../db/index.js";
import {
  FreeGames,
  Item,
  Offer,
  type OfferType,
  PriceEngine,
  type PriceEngineType,
} from "../models/index.js";
import { regions } from "../utils/countries.js";
import { getImage } from "../utils/get-image.js";
import { consola } from "../utils/logger.js";
import { toOfferCards, wantsExpandedOffers } from "../utils/offer-card.js";
import {
  getLocaleOrErrorResponse,
  getLocalizedCacheTtlSeconds,
  localeCacheSegment,
  localizeOffer,
  localizeOffers,
} from "../utils/offer-localization.js";
import { orderOffersObject } from "../utils/order-offers-object.js";

const app = new Hono();

const OG_CACHE_CONTROL = "public, max-age=86400, stale-while-revalidate=604800";
const OG_CDN_CACHE_CONTROL =
  "public, max-age=2592000, stale-while-revalidate=604800";
const LIST_CACHE_CONTROL =
  "public, max-age=60, s-maxage=300, stale-while-revalidate=600";
const LIST_CDN_CACHE_CONTROL =
  "public, max-age=300, stale-while-revalidate=3600";

const toPlainObject = (value: unknown): Record<string, unknown> => {
  if (!value || typeof value !== "object") {
    return {};
  }

  const candidate = value as { toObject?: unknown };
  if (typeof candidate.toObject === "function") {
    return candidate.toObject() as Record<string, unknown>;
  }

  return value as Record<string, unknown>;
};

const normalizeCountriesBlacklist = (value: unknown) => {
  if (Array.isArray(value)) {
    return value.filter(
      (country): country is string => typeof country === "string",
    );
  }

  if (typeof value === "string" && value.length > 0) {
    return [value];
  }

  return [];
};

const normalizeFreeGamesOffer = (offer: OfferType) => {
  const orderedOffer = orderOffersObject(offer);

  return {
    ...orderedOffer,
    countriesBlacklist: normalizeCountriesBlacklist(
      orderedOffer.countriesBlacklist,
    ),
  };
};

const normalizeGiveaway = (
  giveaway: unknown,
  offerId: string,
  historical?: unknown,
) => {
  const giveawayObject = toPlainObject(giveaway);
  const normalized: Record<string, unknown> = {
    ...giveawayObject,
    offerId:
      typeof giveawayObject.offerId === "string"
        ? giveawayObject.offerId
        : offerId,
    platform:
      typeof giveawayObject.platform === "string"
        ? giveawayObject.platform
        : null,
  };

  if (historical !== undefined) {
    normalized.historical = historical;
  }

  return normalized;
};

app.get("/", async (c) => {
  const localeResult = getLocaleOrErrorResponse(c);
  if (localeResult.errorResponse) {
    return localeResult.errorResponse;
  }
  const { locale } = localeResult;
  const now = new Date();
  const expand = wantsExpandedOffers(c);
  const country = c.req.query("country");
  const cookieCountry = getCookie(c, "EGDATA_COUNTRY");
  const selectedCountry = country ?? cookieCountry ?? "US";

  const region = Object.keys(regions).find((r) =>
    regions[r].countries.includes(selectedCountry),
  );
  if (!region) {
    c.status(404);
    return c.json({ message: "Country not found" });
  }

  // Helper: unwrap Promise.allSettled results
  const unwrap = <T,>(r: PromiseSettledResult<T>): T | null =>
    r.status === "fulfilled" ? r.value : null;

  const fetchOfferAndPriceAndHistory = async <H,>(
    offerId: string,
    getHistory: () => PromiseLike<H>,
  ) => {
    const [offerR, priceR, histR] = await Promise.allSettled([
      Offer.findOne({ id: offerId }),
      PriceEngine.findOne({ offerId, region }),
      getHistory(),
    ]);
    return {
      offer: unwrap(offerR),
      price: unwrap(priceR),
      historical: unwrap(histR),
    } as {
      offer: OfferType | null;
      price: PriceEngineType | null;
      historical: H | null;
    };
  };

  const fetchItemsForOffer = async (offer: OfferType) => {
    const itemsSpecified: string[] = offer.items.map((i) => i.id);
    const subItems = await db.db
      .collection<{ _id: string; subItems: Array<{ id: string }> }>(
        "offersubitems",
      )
      .find(
        { _id: offer.id },
        {
          projection: {
            subItems: 1,
          },
        },
      )
      .toArray();
    const subItemIds = subItems.flatMap((i) => i.subItems.map((s) => s.id));
    return Item.find({
      $or: [
        { id: { $in: [...itemsSpecified, ...subItemIds] } },
        { linkedOffers: offer.id },
      ],
    });
  };

  const [freeGamesR, mobileFreebiesR] = await Promise.allSettled([
    FreeGames.find({ endDate: { $gte: now } }, undefined, {
      sort: { endDate: 1 },
    }),
    db.db
      .collection<{
        platform: string;
        offerId: string;
        startDate: Date;
        endDate: Date;
      }>("mobile-freebies")
      .find({ endDate: { $gte: now } }, { sort: { endDate: 1 } })
      .toArray(),
  ]);

  const freeGames = unwrap(freeGamesR) ?? [];
  const mobileFreebies = unwrap(mobileFreebiesR) ?? [];

  type Source = {
    list: Array<Record<string, unknown>>;
    getOfferId: (g: Record<string, unknown>) => string;
    getHistory: (offerId: string) => PromiseLike<unknown>;
    toPojo: (g: unknown) => Record<string, unknown>;
  };

  const getStringField = (record: Record<string, unknown>, key: string) =>
    typeof record[key] === "string" ? record[key] : "";

  const sources: Source[] = [
    {
      list: freeGames as Array<Record<string, unknown>>,
      getOfferId: (g) => getStringField(g, "id"),
      getHistory: (id: string) => FreeGames.find({ id }),
      toPojo: toPlainObject,
    },
    {
      list: mobileFreebies as Array<Record<string, unknown>>,
      getOfferId: (g) => getStringField(g, "offerId"),
      getHistory: (offerId: string) =>
        db.db.collection("mobile-freebies").findOne({ offerId }),
      toPojo: toPlainObject,
    },
  ];

  const enriched = await Promise.all(
    sources.flatMap((src) =>
      src.list.map(async (game) => {
        const offerId = src.getOfferId(game);
        const { offer, price, historical } = await fetchOfferAndPriceAndHistory(
          offerId,
          () => src.getHistory(offerId),
        );

        if (!offer) {
          return {
            giveaway: normalizeGiveaway(
              src.toPojo(game),
              offerId,
              historical ?? null,
            ),
          };
        }

        const items = await fetchItemsForOffer(offer);
        const normalizedOffer = normalizeFreeGamesOffer(
          typeof offer.toObject === "function" ? offer.toObject() : offer,
        );
        const priceByOfferId = new Map([[offer.id, price ?? null]]);
        const [offerPayload] = expand
          ? [await localizeOffer(normalizedOffer, locale)]
          : await toOfferCards([normalizedOffer], locale, priceByOfferId);
        return {
          ...offerPayload,
          items,
          giveaway: normalizeGiveaway(
            src.toPojo(game),
            offerId,
            historical ?? null,
          ),
          price: price ?? null,
        };
      }),
    ),
  );

  return c.json(enriched, 200, {
    "Cache-Control": LIST_CACHE_CONTROL,
    "CDN-Cache-Control": LIST_CDN_CACHE_CONTROL,
  });
});

app.get("/history", async (c) => {
  const localeResult = getLocaleOrErrorResponse(c);
  if (localeResult.errorResponse) {
    return localeResult.errorResponse;
  }
  const { locale } = localeResult;
  const country = c.req.query("country");
  const cookieCountry = getCookie(c, "EGDATA_COUNTRY");
  const limit = Math.min(Number.parseInt(c.req.query("limit") || "10", 10), 25);
  const page = Math.max(Number.parseInt(c.req.query("page") || "1", 10), 1);
  const skip = (page - 1) * limit;

  const selectedCountry = country ?? cookieCountry ?? "US";

  // Get the region for the selected country
  const region = Object.keys(regions).find((r) =>
    regions[r].countries.includes(selectedCountry),
  );

  if (!region) {
    c.status(404);
    return c.json({
      message: "Country not found",
    });
  }

  const expand = wantsExpandedOffers(c);
  const cacheKey = `giveaways-history:${region}:${page}:${limit}:${localeCacheSegment(
    locale,
  )}:${expand ? "full" : "card"}`;

  const cached = await client.get(cacheKey);

  if (cached) {
    return c.json(JSON.parse(cached), 200, {
      "Cache-Control": LIST_CACHE_CONTROL,
      "CDN-Cache-Control": LIST_CDN_CACHE_CONTROL,
    });
  }

  const freeGames = await FreeGames.find({}, null, {
    sort: {
      endDate: -1,
    },
    limit,
    skip,
  });

  const [offersData, pricesData] = await Promise.allSettled([
    Offer.find({
      id: { $in: freeGames.map((g) => g.id) },
    }),
    PriceEngine.find({
      offerId: { $in: freeGames.map((g) => g.id) },
      region,
    }),
  ]);

  const offers = offersData.status === "fulfilled" ? offersData.value : [];
  const prices = pricesData.status === "fulfilled" ? pricesData.value : [];

  const priceByOfferId = new Map(prices.map((price) => [price.offerId, price]));

  const result = await Promise.all(
    freeGames.map(async (game) => {
      const offer = offers.find((o) => o.id === game.id);
      const price = priceByOfferId.get(game.id) ?? null;

      if (!offer) {
        return {
          giveaway: game,
        };
      }

      if (expand) {
        return {
          ...(await localizeOffer(
            orderOffersObject(offer?.toObject()),
            locale,
          )),
          price,
          giveaway: game,
        };
      }

      const [card] = await toOfferCards([offer], locale, priceByOfferId);

      return {
        ...card,
        price,
        giveaway: game,
      };
    }),
  );

  await client.set(
    cacheKey,
    JSON.stringify(result),
    "EX",
    getLocalizedCacheTtlSeconds(result, 3600),
  );

  return c.json(result, 200, {
    "Cache-Control": LIST_CACHE_CONTROL,
    "CDN-Cache-Control": LIST_CDN_CACHE_CONTROL,
  });
});

app.patch("/index", async (c) => {
  consola.info(
    "Skipping MeiliSearch free-games index refresh - now using egdata.offers",
  );
  // Free games search now uses the egdata.offers OpenSearch index
  // with filter on freeEntries field instead of separate free-games index
  return c.json({ message: "ok" });
});

interface FreeGamesSearchQuery {
  title?: string;
  offerType?:
    | "IN_GAME_PURCHASE"
    | "BASE_GAME"
    | "EXPERIENCE"
    | "UNLOCKABLE"
    | "ADD_ON"
    | "Bundle"
    | "CONSUMABLE"
    | "WALLET"
    | "OTHERS"
    | "DEMO"
    | "DLC"
    | "VIRTUAL_CURRENCY"
    | "BUNDLE"
    | "DYNAMIC_BUNDLE"
    | "DIGITAL_EXTRA"
    | "EDITION";
  tags?: string[];
  sortBy?:
    | "giveawayDate"
    | "releaseDate"
    | "lastModifiedDate"
    | "effectiveDate"
    | "creationDate"
    | "viewableDate"
    | "pcReleaseDate"
    | "upcoming"
    | "price"
    | "giveaway.endDate"
    | "price.price.discountPrice";
  sortDir?: "asc" | "desc";
  limit?: string;
  page?: string;
  categories?: string[];
  year?: string;
}

app.get("/search", async (c) => {
  const localeResult = getLocaleOrErrorResponse(c);
  if (localeResult.errorResponse) {
    return localeResult.errorResponse;
  }
  const { locale } = localeResult;
  const query = c.req.query() as FreeGamesSearchQuery;

  const country = c.req.query("country");
  const cookieCountry = getCookie(c, "EGDATA_COUNTRY");

  const selectedCountry = country ?? cookieCountry ?? "US";

  // Get the region for the selected country
  const region = Object.keys(regions).find((r) =>
    regions[r].countries.includes(selectedCountry),
  );

  if (!region) {
    c.status(404);
    return c.json({
      message: "Country not found",
    });
  }

  const limit = Math.min(Number.parseInt(query.limit || "10", 10), 50);
  const page = Math.max(Number.parseInt(query.page || "1", 10), 1);
  const skip = (page - 1) * limit;
  const sortDir = query.sortDir || "desc";

  const cacheKey = `free-games-search:${Buffer.from(
    JSON.stringify(query),
  ).toString("base64")}:${limit}:${page}:${localeCacheSegment(locale)}`;

  const cached = await client.get(cacheKey);

  if (cached) {
    return c.json(JSON.parse(cached), 200, {
      "Cache-Control": LIST_CACHE_CONTROL,
      "CDN-Cache-Control": LIST_CDN_CACHE_CONTROL,
    });
  }

  const start = new Date();

  // Build OpenSearch query
  const must: Array<Record<string, unknown>> = [];
  const filter: Array<Record<string, unknown>> = [
    { exists: { field: "freeEntries" } }, // Only free games/giveaways
  ];

  if (query.title) {
    must.push({
      multi_match: {
        query: query.title,
        fields: ["title^3", "description", "id"],
      },
    });
  }

  if (query.offerType) {
    filter.push({ term: { "offerType.keyword": query.offerType } });
  }

  if (query.tags) {
    filter.push({
      terms_set: {
        "tags.id.keyword": {
          terms: query.tags,
          minimum_should_match_script: {
            source: query.tags.length.toString(),
          },
        },
      },
    });
  }

  if (query.categories) {
    filter.push({ terms: { "categories.keyword": query.categories } });
  }

  // Build sort
  const sort: Array<Record<string, { order: "asc" | "desc" }>> = [];
  if (query.sortBy) {
    switch (query.sortBy) {
      case "giveawayDate":
        sort.push({ "freeEntries.endDate": { order: sortDir } });
        break;
      case "price":
        sort.push({
          [`prices.${region}.price.discountPrice`]: { order: sortDir },
        });
        break;
      default:
        sort.push({ [query.sortBy]: { order: sortDir } });
    }
  } else {
    sort.push({ lastModifiedDate: { order: "desc" } });
  }

  const response = await opensearch.search({
    index: "egdata.offers",
    body: {
      from: skip,
      size: limit,
      query: { bool: { must, filter } },
      sort,
    },
  });

  const hits = response.body.hits.hits.map((hit) => hit._source) as OfferType[];

  const prices = await PriceEngine.find({
    offerId: { $in: hits.map((h) => h.id) },
    region,
  });

  const total = response.body.hits.total;
  const totalHits = typeof total === "number" ? total : (total?.value ?? 0);

  const result = {
    elements: await localizeOffers(
      hits.map((h) => {
        const price = prices.find((p) => p.offerId === h.id);
        return {
          ...orderOffersObject(h),
          price: price ?? null,
        };
      }),
      locale,
    ),
    page,
    limit,
    total: totalHits,
  };

  await client.set(
    cacheKey,
    JSON.stringify(result),
    "EX",
    getLocalizedCacheTtlSeconds(result, 60),
  );

  return c.json(result, 200, {
    "Server-Timing": `db;dur=${new Date().getTime() - start.getTime()}`,
  });
});

app.get("/stats", async (c) => {
  const country = c.req.query("country");
  const cookieCountry = getCookie(c, "EGDATA_COUNTRY");

  const selectedCountry = country ?? cookieCountry ?? "US";

  // Get the region for the selected country
  const region = Object.keys(regions).find((r) =>
    regions[r].countries.includes(selectedCountry),
  );

  if (!region) {
    c.status(404);
    return c.json({
      message: "Country not found",
    });
  }

  const cacheKey = `giveaways-stats:${region}:v0.1`;

  const cached = await client.get(cacheKey);

  if (cached) {
    return c.json(JSON.parse(cached), 200, {
      "Cache-Control": LIST_CACHE_CONTROL,
      "CDN-Cache-Control": LIST_CDN_CACHE_CONTROL,
    });
  }

  const giveaways = await FreeGames.find({}, undefined, {
    sort: {
      endDate: -1,
    },
  });

  const [offersData, pricesData] = await Promise.allSettled([
    Offer.find({
      id: { $in: giveaways.map((g) => g.id) },
    }),
    PriceEngine.find({
      offerId: { $in: giveaways.map((g) => g.id) },
      region,
    }),
  ]);

  const offers = offersData.status === "fulfilled" ? offersData.value : [];
  const prices = pricesData.status === "fulfilled" ? pricesData.value : [];

  const offerRepetitions: Record<string, number> = {};

  for (const offer of giveaways) {
    offerRepetitions[offer.id] = (offerRepetitions[offer.id] || 0) + 1;
  }

  const singleSellers: Record<string, number> = {};

  for (const offer of offers) {
    if (offer.seller) {
      singleSellers[offer.seller.id as string] =
        (singleSellers[offer.seller.id as string] || 0) + 1;
    }
  }

  const result: {
    totalValue: {
      currencyCode: string;
      originalPrice: number;
      discountPrice: number;
      discount: number;
      basePayoutPrice: number;
      basePayoutCurrencyCode: string;
      payoutCurrencyExchangeRate: number;
    };
    totalGiveaways: number;
    totalOffers: number;
    repeated: number;
    sellers: number;
  } = {
    totalValue: prices.reduce(
      (acc, p) => {
        return {
          currencyCode: acc.currencyCode,
          originalPrice: acc.originalPrice + p.price.originalPrice,
          discountPrice: acc.discountPrice + p.price.discountPrice,
          discount: acc.discount + p.price.discount,
          basePayoutPrice: acc.basePayoutPrice + p.price.basePayoutPrice,
          basePayoutCurrencyCode: acc.basePayoutCurrencyCode,
          payoutCurrencyExchangeRate: acc.payoutCurrencyExchangeRate,
        };
      },
      {
        currencyCode: prices[0].price.currencyCode,
        originalPrice: 0,
        discountPrice: 0,
        discount: 0,
        basePayoutPrice: 0,
        basePayoutCurrencyCode: prices[0].price.basePayoutCurrencyCode,
        payoutCurrencyExchangeRate: prices[0].price.payoutCurrencyExchangeRate,
      },
    ),
    totalOffers: offers.length,
    totalGiveaways: giveaways.length,
    // Sum all the repeated offers (1 is not repeated)
    repeated: Object.values(offerRepetitions).filter((count) => count > 1)
      .length,
    sellers: Object.keys(singleSellers).length,
  };

  await client.set(cacheKey, JSON.stringify(result), "EX", 3600);

  return c.json(result, 200, {
    "Cache-Control": LIST_CACHE_CONTROL,
    "CDN-Cache-Control": LIST_CDN_CACHE_CONTROL,
  });
});

app.get("/og", async (c) => {
  const country = c.req.query("country");
  const cookieCountry = getCookie(c, "EGDATA_COUNTRY");

  const selectedCountry = country ?? cookieCountry ?? "US";

  // Get the region for the selected country
  const region = Object.keys(regions).find((r) =>
    regions[r].countries.includes(selectedCountry),
  );

  if (!region) {
    c.status(404);
    return c.json({
      message: "Country not found",
    });
  }

  const freeGames = await FreeGames.find(
    {
      endDate: { $gte: new Date() },
    },
    null,
    {
      sort: {
        endDate: 1,
      },
    },
  );

  const hash = createHash("sha256");
  hash.update(JSON.stringify(freeGames));

  const hexHash = hash.digest("hex");

  // Check if the image already exists in the database
  const cachedImage = await db.db.collection("freebies-og").findOne({
    hash: hexHash,
  });

  if (cachedImage) {
    return c.json(
      {
        id: cachedImage.imageId,
      },
      200,
      {
        "Cache-Control": OG_CACHE_CONTROL,
        "CDN-Cache-Control": OG_CDN_CACHE_CONTROL,
        Vary: "Accept-Encoding",
      },
    );
  }

  const games = await Promise.all(
    freeGames.map(async (game) => {
      const [offerData, priceData, historicalData] = await Promise.allSettled([
        Offer.findOne({
          id: game.id,
        }),
        PriceEngine.findOne({
          offerId: game.id,
          region: region,
        }),
        FreeGames.find({
          id: game.id,
        }),
      ]);

      const offer = offerData.status === "fulfilled" ? offerData.value : null;
      const price = priceData.status === "fulfilled" ? priceData.value : null;
      const historical =
        historicalData.status === "fulfilled" ? historicalData.value : [];

      if (!offer) {
        return {
          giveaway: game,
        };
      }

      return {
        ...orderOffersObject(offer?.toObject()),
        giveaway: { ...game.toObject(), historical },
        price: price ?? null,
      };
    }),
  );

  const svg = await satori(
    <div
      style={{
        width: "1300px",
        height: "630px",
        display: "flex",
        flexDirection: "column",
        background: "#001B3D",
        fontFamily: "Inter, sans-serif",
        position: "relative",
        overflow: "hidden",
      }}
    >
      {/* Gradient Background */}
      <div
        style={{
          position: "absolute",
          top: 0,
          left: 0,
          right: 0,
          bottom: 0,
          background:
            "linear-gradient(135deg, rgba(0, 27, 61, 1) 0%, rgba(0, 9, 19, 1) 100%)",
        }}
      />
      {/* Background Pattern */}
      <div
        style={{
          position: "absolute",
          top: 0,
          left: 0,
          right: 0,
          bottom: 0,
          backgroundImage:
            "linear-gradient(to bottom, rgba(0, 120, 242, 0.05) 1px, transparent 1px), linear-gradient(90deg, rgba(0, 120, 242, 0.05) 1px, transparent 1px)",
          backgroundSize: "30px 30px",
          opacity: 0.3,
        }}
      />
      {/* Content Container */}
      <div
        style={{
          padding: "60px",
          flex: 1,
          display: "flex",
          flexDirection: "column",
          position: "relative",
          zIndex: 1,
        }}
      >
        {/* Header */}
        <div
          style={{
            marginBottom: "40px",
            display: "flex",
            flexDirection: "column",
          }}
        >
          <div
            style={{
              fontSize: "32px",
              color: "rgba(255, 255, 255, 0.9)",
              marginBottom: "16px",
              textTransform: "uppercase",
              letterSpacing: "0.05em",
            }}
          >
            This Week on Epic Games
          </div>
          <div
            style={{
              fontSize: "72px",
              fontWeight: 800,
              color: "#FFFFFF",
              textShadow: "0 0 30px rgba(0, 120, 242, 0.3)",
            }}
          >
            FREE GAMES
          </div>
        </div>
        {/* Games Grid */}
        <div
          style={{
            display: "flex",
            gap: "20px",
          }}
        >
          {games.map((game) => {
            const gameRecord = game as Record<string, any>;
            const giveawayRecord = gameRecord.giveaway as Record<string, any>;
            const gameTitle =
              gameRecord.title ?? giveawayRecord?.title ?? "Free game";
            const gameKey =
              gameRecord.id ??
              giveawayRecord?.id ??
              giveawayRecord?.offerId ??
              gameTitle;
            const keyImages = Array.isArray(gameRecord.keyImages)
              ? gameRecord.keyImages
              : [];

            return (
              <div
                key={String(gameKey)}
                style={{
                  display: "flex",
                  flexDirection: "column",
                  flex: 1,
                  background: "rgba(255, 255, 255, 0.05)",
                  borderRadius: "12px",
                  padding: "24px",
                  border: "1px solid rgba(255, 255, 255, 0.1)",
                  boxShadow: "0 20px 40px rgba(0, 0, 0, 0.3)",
                }}
              >
                <div
                  style={{
                    width: "100%",
                    height: "200px",
                    background: "rgba(0, 120, 242, 0.1)",
                    borderRadius: "8px",
                    marginBottom: "16px",
                    display: "flex",
                    alignItems: "center",
                    justifyContent: "center",
                    fontSize: "48px",
                    color: "#0078F2",
                    fontWeight: "bold",
                  }}
                >
                  <img
                    alt={gameTitle}
                    src={
                      getImage(keyImages, [
                        "DieselGameBoxWide",
                        "OfferImageWide",
                        "Featured",
                        "DieselStoreFrontWide",
                        "VaultClosed",
                      ])?.url
                    }
                    style={{
                      width: "100%",
                      height: "100%",
                      objectFit: "cover",
                      borderRadius: "8px",
                    }}
                  />
                </div>
                <div
                  style={{
                    fontSize: "24px",
                    fontWeight: "bold",
                    color: "white",
                    marginBottom: "8px",
                  }}
                >
                  {gameTitle}
                </div>
                <div
                  style={{
                    fontSize: "16px",
                    color: "rgba(255, 255, 255, 1)",
                    display: "flex",
                  }}
                >
                  {giveawayRecord.startDate.toLocaleString("en-UK", {
                    month: "short",
                    day: "numeric",
                    year: undefined,
                  })}{" "}
                  -{" "}
                  {giveawayRecord.endDate.toLocaleString("en-UK", {
                    month: "short",
                    day: "numeric",
                    year: undefined,
                  })}
                </div>
              </div>
            );
          })}
        </div>
      </div>
    </div>,
    {
      width: 1300,
      height: 630,
      fonts: [
        {
          name: "Roboto",
          data: readFileSync(resolve("./src/static/Roboto-Light.ttf")),
          weight: 400,
          style: "normal",
        },
      ],
    },
  );

  const resvg = new Resvg(svg, {
    font: {
      fontFiles: [resolve("./src/static/Roboto-Light.ttf")],
      loadSystemFonts: false,
    },
    fitTo: {
      mode: "width",
      value: 1400,
    },
  });
  const pngData = resvg.render();
  const pngBuffer = pngData.asPng();

  const cfImagesUrl =
    "https://api.cloudflare.com/client/v4/accounts/7da0b3179a5b5ef4f1a2d1189f072d0b/images/v1";
  const accessToken = process.env.CF_IMAGES_KEY;

  const formData = new FormData();
  formData.set(
    "file",
    new Blob([pngBuffer], { type: "image/png" }),
    // Generate a hash from the free games data
    `freebies-og/${hexHash}.png`,
  );

  const response = await fetch(cfImagesUrl, {
    method: "POST",
    headers: {
      Authorization: `Bearer ${accessToken}`,
    },
    body: formData,
  });

  if (!response.ok) {
    console.error("Failed to upload image", await response.json());
    return c.json({ error: "Failed to upload image" }, 400);
  }

  const responseData = (await response.json()) as { result: { id: string } };

  // Save the image ID in the database
  await db.db.collection("freebies-og").updateOne(
    {
      id: responseData.result.id,
    },
    {
      $set: {
        imageId: responseData.result.id,
        hash: hexHash,
      },
    },
    {
      upsert: true,
    },
  );

  return c.json(
    {
      id: responseData.result.id,
    },
    200,
    {
      "Cache-Control": OG_CACHE_CONTROL,
      "CDN-Cache-Control": OG_CDN_CACHE_CONTROL,
      Vary: "Accept-Encoding",
    },
  );
});

app.get("/mobile", async (c) => {
  const localeResult = getLocaleOrErrorResponse(c);
  if (localeResult.errorResponse) {
    return localeResult.errorResponse;
  }
  const { locale } = localeResult;
  const country = c.req.query("country");
  const cookieCountry = getCookie(c, "EGDATA_COUNTRY");

  const selectedCountry = country ?? cookieCountry ?? "US";

  // Get the region for the selected country
  const region = Object.keys(regions).find((r) =>
    regions[r].countries.includes(selectedCountry),
  );

  if (!region) {
    c.status(404);
    return c.json({
      message: "Country not found",
    });
  }

  const freeGames = await db.db
    .collection<{
      offerId: string;
      startDate: Date;
      endDate: Date;
    }>("mobile-freebies")
    .find({
      startDate: { $lte: new Date() },
      endDate: { $gte: new Date() },
    })
    .toArray();

  const result = await Promise.all(
    freeGames.map(async (game) => {
      const offer = await Offer.findOne({
        id: game.offerId,
      });

      if (!offer) {
        console.error(`Offer not found for game ${game.offerId}`);
        return null;
      }

      const price = await PriceEngine.findOne({
        offerId: game.offerId,
        region,
      });

      return {
        ...(await localizeOffer(
          normalizeFreeGamesOffer(offer?.toObject()),
          locale,
        )),
        giveaway: normalizeGiveaway(game, game.offerId),
        price: price ?? null,
      };
    }),
  );

  return c.json(
    result.filter((r) => r !== null),
    200,
  );
});

app.get("/sellers", async (c) => {
  const sellers = await db.db
    .collection("freegames")
    .aggregate(
      [
        {
          $group: {
            _id: "$id",
            doc: { $first: "$$ROOT" },
          },
        },
        { $replaceRoot: { newRoot: "$doc" } },
        {
          $lookup: {
            from: "offers",
            localField: "id",
            foreignField: "id",
            as: "offer",
          },
        },
        { $unwind: "$offer" },
        {
          $group: {
            _id: {
              sellerId: "$offer.seller.id",
              sellerName: "$offer.seller.name",
            },
            totalSingleGames: { $sum: 1 },
          },
        },
        {
          $project: {
            _id: 0,
            sellerId: "$_id.sellerId",
            sellerName: "$_id.sellerName",
            totalSingleGames: 1,
          },
        },
        { $sort: { totalSingleGames: -1 } },
      ],
      { maxTimeMS: 60000, allowDiskUse: true },
    )
    .toArray();

  return c.json(sellers, 200);
});

export default app;
