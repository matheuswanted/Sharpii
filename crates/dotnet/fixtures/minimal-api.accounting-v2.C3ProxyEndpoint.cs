using Accounting.Integrations.Api.Adapters.C3;
using Accounting.Integrations.Api.Domain.Repositories;
using Accounting.Integrations.Api.Infrastructure.Extensions;
using Microsoft.AspNetCore.Mvc;

namespace Accounting.Integrations.Api.Infrastructure.Endpoints;

public class C3ProxyEndpoint : IEndpoint
{
    public void Register(WebApplication builder)
    {
        var group = builder.MapGroup("api/v1/c3-proxy/{clientUuid:guid}/{*c3Path}")
            .RequireAuthorization()
            .WithTags("C3 Proxy")
            .WithDescription("Proxies any HTTP requests to C3 API with JWT authentication.")
            .WithOpenApi();

        group.MapGet("", RedirectToC3)
            .WithName("C3GetProxyEndpoint");
        group.MapPost("", RedirectToC3)
            .WithName("C3PostProxyEndpoint");
        group.MapPut("", RedirectToC3)
            .WithName("C3PutProxyEndpoint");
        group.MapPatch("", RedirectToC3)
            .WithName("C3PatchProxyEndpoint");
        group.MapDelete("", RedirectToC3)
            .WithName("C3DeleteProxyEndpoint");
    }

    private static async Task RedirectToC3(
        HttpContext context,
        [FromRoute] Guid clientUuid,
        [FromRoute] string c3Path,
        [FromServices] IClientRepository clientRepository,
        [FromServices] IC3HttpClient httpClient,
        [FromServices] ILogger<C3ProxyEndpoint> logger)
    {
        var client = await clientRepository.GetClient(clientUuid) as C3Client;
        if (client is null)
        {
            logger.LogWarning("C3 proxy: client {ClientUuid} not found or not a C3 client", clientUuid);
            context.Response.StatusCode = 404;
            return;
        }

        var credentials = client.Credentials;
        if (string.IsNullOrEmpty(credentials.BaseUrl))
        {
            logger.LogWarning("C3 proxy: client {ClientUuid} has no BaseUrl configured", clientUuid);
            context.Response.StatusCode = 400;
            return;
        }

        var targetUrl = $"{credentials.BaseUrl.TrimEnd('/')}/{c3Path}";
        var proxiedRequest = new HttpRequestMessage(new HttpMethod(context.Request.Method), new Uri(targetUrl));

        await proxiedRequest.Proxy(context.Request);

        var response = await httpClient.SendAsync(proxiedRequest, credentials);

        await context.Response.Proxy(response);
    }
}
