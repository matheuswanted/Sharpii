using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Mvc;
using VendorSmart.Core.Common.Responses;
using VendorSmart.Core.Vendors.UseCases.CommunityRelationships.CommandHandlers;
using VendorSmart.Core.Vendors.UseCases.CommunityRelationships.QueryHandlers;

namespace VendorSmart.Core.Vendors.Endpoints;

[Authorize]
[ApiController]
[Route("api/v1/community-relationships")]
public class CommunityRelationshipsController : ControllerBase
{
    [HttpGet]
    [ProducesResponseType(typeof(Page<CommunityRelationshipResponse>), 200)]
    public async Task<VsApiResult<Page<CommunityRelationshipResponse>>> GetCommunityRelationships(
        [FromServices] GetCommunityRelationshipListQueryHandler queryHandler,
        [FromQuery] GetCommunityRelationshipsQuery query)
    {
        return await queryHandler.Execute(query);
    }

    [HttpGet("lookup")]
    [ProducesResponseType(typeof(ListView<CommunityRelationshipLookupView>), 200)]
    public async Task<VsApiResult<ListView<CommunityRelationshipLookupView>>> CommunityRelationshipsLookup(
        [FromServices] CommunityRelationshipLookupQueryHandler queryHandler,
        [FromQuery] CommunityRelationshipsLookupQuery query)
    {
        return await queryHandler.Execute(query);
    }

    [HttpGet]
    [Route("{uuid}")]
    [ProducesResponseType(200)]
    public async Task<VsApiResult<CommunityRelationshipDetailsResponse>> GetCommunityRelationship(
        [FromServices] GetCommunityRelationshipQueryHandler queryHandler,
        [FromRoute] Guid uuid)
    {
        return await queryHandler.Execute(uuid);
    }

    [HttpPost]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> CreateCommunityRelationship(
        [FromServices] CreateCommunityRelationshipCommandHandler createHandler,
        [FromBody] CreateCommunityRelationshipCommand command)
    {
        return await createHandler.Execute(command);
    }

    [HttpPut]
    [Route("{uuid}")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> UpdateCommunityRelationship(
        [FromRoute] Guid uuid,
        [FromServices] UpdateCommunityRelationshipCommandHandler updateHandler,
        [FromBody] UpdateCommunityRelationshipCommand command)
    {
        return await updateHandler.Execute(uuid, command);
    }

    [HttpDelete]
    [Route("{uuid}")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> DeleteCommunityRelationship(
        [FromRoute] Guid uuid,
        [FromServices] DeleteCommunityRelationshipCommandHandler deleteHandler)
    {
        return await deleteHandler.Execute(uuid);
    }

    [HttpPut]
    [Route("{uuid}/status")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> UpdateCommunityRelationshipStatus(
        [FromRoute] Guid uuid,
        [FromBody] UpdateCommunityRelationshipStatusCommand command,
        [FromServices] UpdateCommunityRelationshipStatusCommandHandler handler)
    {
        return await handler.Execute(uuid, command);
    }
}
