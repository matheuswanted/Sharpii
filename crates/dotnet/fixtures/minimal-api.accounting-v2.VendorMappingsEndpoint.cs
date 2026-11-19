using Accounting.Integrations.Api.Adapters;
using Accounting.Integrations.Api.Application.Messages;
using Accounting.Integrations.Api.Application.UseCases.AccountingSync.SyncVendors;
using Accounting.Integrations.Api.Application.UseCases.VendorManagement.ExemptVendor;
using Accounting.Integrations.Api.Application.UseCases.VendorManagement.InviteVendor;
using Accounting.Integrations.Api.Application.UseCases.VendorManagement.VendorMappings;
using Accounting.Integrations.Api.Domain.Repositories;
using Accounting.Integrations.Api.Domain.ValueObjects;
using Accounting.Integrations.Api.Infrastructure.Endpoints.Results;
using Microsoft.AspNetCore.Http.HttpResults;
using Microsoft.AspNetCore.Mvc;
using VendorMappingResponse = Accounting.Integrations.Api.Application.UseCases.VendorManagement.VendorMappings.VendorMappingResponse;

namespace Accounting.Integrations.Api.Infrastructure.Endpoints;

public record VendorIdentifiedResponse(
    Guid VendorProfileUuid,
    Guid? OldVendorProfileUuid,
    bool OldProfileDeleted,
    Guid VendorMappingUuid,
    SourceSystem SourceSystem
);

public record IdentifyVendorRequest(
    Guid ClientUuid,
    Vendor Vendor,
    bool HasFinancialActivityLastYear = true
);

public class VendorMappingsEndpoint : IEndpoint
{
    public void Register(WebApplication builder)
    {
        var managementCompanyRoutes = builder
            .MapGroup("api/v1/management-companies/{managementCompanyId:int}/vendors/{vendorUuid:guid}/vendor-mappings")
            .WithTags("VendorMappings")
            .RequireAuthorization();

        managementCompanyRoutes.MapPut("/exempt", ExemptVendor)
            .WithName("ExemptVendor")
            .WithDescription("Set the vendor to exempt")
            .WithOpenApi();

        managementCompanyRoutes.MapPut("/invite", InviteVendor)
            .WithName("Invite vendor")
            .WithDescription("DEPRECATED - use POST {core-api}/api/v1/vendor-invites.")
            .AddOpenApiOperationTransformer((operation, _, _) => {
                operation.Deprecated = true;
                return Task.CompletedTask;
            });

        managementCompanyRoutes.MapGet("", GetVendorMappingDetails)
            .WithName("Vendor Mapping Details")
            .WithDescription("Get vendor mapping details")
            .WithOpenApi();

        var group = builder
            .MapGroup("api/v1/vendor-mappings")
            .RequireAuthorization()
            .WithTags("VendorMappings")
            .WithOpenApi();

        group.MapGet("", GetVendorMappings)
            .WithName("GetVendorMappings")
            .WithDescription("Get all vendor mappings for a vendorUuid")
            .WithOpenApi();

        group.MapPost("", IdentifyVendor)
            .WithName("IdentifyVendor")
            .WithDescription("Identifies a vendor from an integration client. It returns the mapping ID for the given client and the profile ID that links the source system vendor to one VendorSmart profile.")
            .WithOpenApi();

        group.MapGet("/{uuid:guid}", GetVendorMapping)
            .WithName("GetVendorMapping")
            .WithDescription("Get a vendor mapping by uuid")
            .WithOpenApi();
    }

    private static async Task<Results<Ok<VendorIdentifiedResponse>, ProblemHttpResult>> IdentifyVendor(IdentifyVendorRequest vendor,
        [FromServices] SyncVendorSubscriber syncVendorSubscriber,
        [FromServices] IClientRepository clientRepository)
    {
        vendor.Vendor.TaxId = TaxIdUtils.CleanUp(vendor.Vendor.TaxId);
        var response = await syncVendorSubscriber.SyncAsync(new SyncVendorData {
            ClientUuid = vendor.ClientUuid,
            HasFinancialActivityLastYear = vendor.HasFinancialActivityLastYear,
            Vendor = vendor.Vendor
        });
        if (response.Error is not null)
        {
            return ResultAdapter.Adapt(response.Error);
        }
        if (response.Value is null)
        {
            return ResultAdapter.Adapt(new Error("Vendor Mapping subscription result is null", "Vendor Mapping subscription result is null", ErrorType.Validation, "vendor.mapping.subscription.error"));
        }
        var vendorSyncedResponse = response.Value;
        return TypedResults.Ok(new VendorIdentifiedResponse(
            VendorProfileUuid: vendorSyncedResponse.VendorProfileUuid,
            VendorMappingUuid: vendorSyncedResponse.VendorMappingUuids,
            OldVendorProfileUuid: vendorSyncedResponse.OldVendorProfileUuid,
            OldProfileDeleted: vendorSyncedResponse.OldProfileDeleted,
            SourceSystem: vendorSyncedResponse.SourceSystem
        ));
    }

    private static async Task<Results<Ok<VendorMappingDetailsResponse>, ProblemHttpResult>> GetVendorMapping(
        [FromRoute] Guid uuid,
        [FromServices] IGetVendorMappingQueryHandler handler)
    {
        return ResultAdapter.Adapt(await handler.Execute(uuid));
    }

    private static async Task<Results<Ok<List<VendorMappingSourceReference>>, ProblemHttpResult>> GetVendorMappings(
        [AsParameters] GetVendorMappingsQuery query,
        [FromServices] IGetVendorMappingsQueryHandler handler)
    {
        return ResultAdapter.Adapt(await handler.Execute(query));
    }

    private static async Task<Results<Ok<VendorExemptResponse>, ProblemHttpResult>> ExemptVendor(
        [FromRoute] int managementCompanyId,
        [FromRoute] Guid vendorUuid,
        [FromBody] ExemptVendorRequest request,
        [FromServices] IExemptVendorCommandHandler handler
    )
    {
        return ResultAdapter.Adapt(await handler.Execute(managementCompanyId, vendorUuid, request));
    }

    [Obsolete("Use core-api POST /api/v1/vendor-invites.")]
    private static async Task<Results<Ok<InviteVendorResponse>, ProblemHttpResult>> InviteVendor(
        [FromRoute] int managementCompanyId,
        [FromRoute] Guid vendorUuid,
        [FromBody] InviteVendorRequest request,
        [FromServices] IInviteVendorHandler handler)
    {
        return ResultAdapter.Adapt(await handler.Execute(managementCompanyId, vendorUuid, request));
    }

    private static async Task<Results<Ok<VendorMappingResponse>, ProblemHttpResult>> GetVendorMappingDetails(
        [FromRoute] int managementCompanyId,
        [FromRoute] Guid vendorUuid,
        [FromServices] IGetVendorMappingHandler handler)
    {
        return ResultAdapter.Adapt(await handler.ExecuteAsync(managementCompanyId, vendorUuid));
    }
}
